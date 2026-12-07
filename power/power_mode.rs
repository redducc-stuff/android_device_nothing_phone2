/*
 * SPDX-FileCopyrightText: 2026 The LineageOS Project
 * SPDX-FileCopyrightText: 2026 The PenguinOS Project
 * SPDX-License-Identifier: Apache-2.0
 */

//! phone2 (cape) power HAL extension, from the sm8750-common one.
//! Battery Saver (Mode::LOW_POWER) caps CPU and GPU max frequency, and game loading screens
//! (Mode::GAME_LOADING) get a short CPU boost.

use android_hardware_power::aidl::android::hardware::power::{Boost::Boost, Mode::Mode};
use log::{info, warn};
use std::fs;
use std::sync::{Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

/// Per cluster values in kHz: little, big, prime. Zero leaves the cluster alone.
type Freqs = [i32; 3];

// Battery Saver CPU limits, stock max is 1804800/2496000/2995200.
const LOW_POWER_MAX: Freqs = [0, 1555200, 1881600];
// GPU max power level for Battery Saver. Higher index means lower frequency; level 7 is 515 MHz
// (top level is 900 MHz).
const LOW_POWER_GPU_LEVEL: i32 = 7;
// Game loading screens (GameManager Mode::GAME_LOADING): raise the CPU floors so level loads
// finish faster. Capped by GAME_LOADING_MAX in case the framework never clears the mode.
const GAME_LOADING_MIN: Freqs = [0, 1555200, 1881600];
const GAME_LOADING_MAX: Duration = Duration::from_millis(10000);
const GPU_MAX_PWRLEVEL: &str = "/sys/class/kgsl/kgsl-3d0/max_pwrlevel";
const CPUFREQ: &str = "/sys/devices/system/cpu/cpufreq";

fn cluster_value(freqs: Freqs, cluster: usize) -> i32 {
    freqs.get(cluster).copied().unwrap_or(0)
}

fn read_int(path: &str) -> Option<i32> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn write(path: &str, value: i32) -> bool {
    match fs::write(path, value.to_string()) {
        Ok(()) => true,
        Err(e) => {
            warn!("Cannot write {value} to {path}: {e}");
            false
        }
    }
}

/// cpufreq policy directories, ordered by their first CPU.
fn cpufreq_policies() -> Vec<String> {
    let mut policies: Vec<(u32, String)> = fs::read_dir(CPUFREQ)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let cpu = name.strip_prefix("policy")?.parse().ok()?;
            Some((cpu, format!("{CPUFREQ}/{name}")))
        })
        .collect();
    policies.sort();
    policies.into_iter().map(|(_, path)| path).collect()
}

struct Policy {
    min_freq: String,
    max_freq: String,
    bottom: i32,
    top: i32,
    applied_min: i32,
    applied_max: i32,
}

#[derive(Default)]
struct Limits {
    policies: Vec<Policy>,
    low_power: bool,
    /// Set while a loading boost runs.
    loading_until: Option<Instant>,
}

impl Limits {
    fn apply(&mut self) {
        let loading = self.loading_until.is_some();
        for (c, policy) in self.policies.iter_mut().enumerate() {
            let mut max = policy.top;
            let cap = cluster_value(LOW_POWER_MAX, c);
            if self.low_power && cap > 0 {
                max = max.min(cap);
            }
            if max > 0 && max != policy.applied_max && write(&policy.max_freq, max) {
                policy.applied_max = max;
            }

            let mut min = policy.bottom;
            if loading {
                min = min.max(cluster_value(GAME_LOADING_MIN, c));
            }
            if min > 0 && min != policy.applied_min && write(&policy.min_freq, min) {
                policy.applied_min = min;
            }
        }
    }
}

/// The limits are written to the kernel nodes directly. scaling_min_freq and scaling_max_freq
/// are frequency QoS requests of their own, and kgsl applies thermal limits separately from
/// max_pwrlevel, so thermal-engine still wins. Releasing a limit writes the cpuinfo bounds, the
/// kernel defaults of these requests.
struct FreqLimits {
    limits: Mutex<Limits>,
    changed: Condvar,
}

impl FreqLimits {
    fn get() -> &'static FreqLimits {
        static INSTANCE: OnceLock<FreqLimits> = OnceLock::new();
        INSTANCE.get_or_init(|| {
            let policies = cpufreq_policies()
                .into_iter()
                .filter_map(|dir| {
                    Some(Policy {
                        bottom: read_int(&format!("{dir}/cpuinfo_min_freq"))?,
                        top: read_int(&format!("{dir}/cpuinfo_max_freq"))?,
                        min_freq: format!("{dir}/scaling_min_freq"),
                        max_freq: format!("{dir}/scaling_max_freq"),
                        applied_min: 0,
                        applied_max: 0,
                    })
                })
                .collect();
            // Drop any limits left by a previous instance.
            let mut limits = Limits { policies, ..Default::default() };
            limits.apply();
            write(GPU_MAX_PWRLEVEL, 0);
            thread::Builder::new()
                .name("power-loading".to_owned())
                .spawn(|| FreqLimits::get().expire_loading())
                .expect("Failed to start the loading boost thread");
            FreqLimits { limits: Mutex::new(limits), changed: Condvar::new() }
        })
    }

    fn set_low_power(&self, enabled: bool) {
        let mut limits = self.limits.lock().unwrap();
        if enabled == limits.low_power {
            return;
        }
        limits.low_power = enabled;
        // Battery Saver wins over the loading boost.
        if enabled {
            limits.loading_until = None;
        }
        limits.apply();
        write(GPU_MAX_PWRLEVEL, if enabled { LOW_POWER_GPU_LEVEL } else { 0 });
        info!("Battery saver CPU/GPU cap {}", if enabled { "on" } else { "off" });
    }

    /// The perf HAL resets max_pwrlevel on its battery charging hints; put the cap back.
    fn reassert_gpu_cap(&self) {
        let limits = self.limits.lock().unwrap();
        if limits.low_power && read_int(GPU_MAX_PWRLEVEL) != Some(LOW_POWER_GPU_LEVEL) {
            write(GPU_MAX_PWRLEVEL, LOW_POWER_GPU_LEVEL);
        }
    }

    fn set_game_loading(&self, enabled: bool) {
        let mut limits = self.limits.lock().unwrap();
        limits.loading_until =
            (enabled && !limits.low_power).then(|| Instant::now() + GAME_LOADING_MAX);
        limits.apply();
        self.changed.notify_one();
    }

    /// Ends a loading boost the framework did not clear within GAME_LOADING_MAX.
    fn expire_loading(&self) {
        let mut limits = self.limits.lock().unwrap();
        loop {
            limits = match limits.loading_until {
                None => self.changed.wait(limits).unwrap(),
                Some(until) if Instant::now() >= until => {
                    limits.loading_until = None;
                    limits.apply();
                    limits
                }
                Some(until) => {
                    let timeout = until.saturating_duration_since(Instant::now());
                    self.changed.wait_timeout(limits, timeout).unwrap().0
                }
            };
        }
    }
}

/// Some(supported) for the modes this extension handles.
pub fn is_mode_supported(mode: Mode) -> Option<bool> {
    match mode {
        Mode::LOW_POWER | Mode::GAME_LOADING => Some(true),
        _ => None,
    }
}

/// Returns true when the mode was handled here and the common handling must be skipped.
pub fn set_mode(mode: Mode, enabled: bool) -> bool {
    match mode {
        Mode::LOW_POWER => {
            FreqLimits::get().set_low_power(enabled);
            true
        }
        Mode::GAME_LOADING => {
            FreqLimits::get().set_game_loading(enabled);
            true
        }
        Mode::INTERACTIVE => {
            // Also handled by the common power HAL.
            FreqLimits::get().reassert_gpu_cap();
            false
        }
        _ => false,
    }
}

/// No boosts of its own: the common HAL decides.
pub fn is_boost_supported(_boost: Boost) -> Option<bool> {
    None
}

/// No device boost handling: the common HAL decides.
pub fn set_boost(_boost: Boost, _duration_ms: i32) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cluster_values() {
        assert_eq!(cluster_value(LOW_POWER_MAX, 0), 0);
        assert_eq!(cluster_value(LOW_POWER_MAX, 1), 1555200);
        assert_eq!(cluster_value(LOW_POWER_MAX, 2), 1881600);
        assert_eq!(cluster_value(LOW_POWER_MAX, 3), 0);
    }
}
