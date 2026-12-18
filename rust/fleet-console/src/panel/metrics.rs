use crate::{
    quickview::{fmt_bytes, fmt_percent, fmt_rate},
    sampler::{Meters, Sample},
};
use std::fs;

#[derive(Clone, Copy, Debug, Default)]
pub struct LinuxStats {
    pub gpu: Option<f64>,
    watts: Option<f64>,
    mhz: Option<f64>,
    resident: Option<u64>,
    limit: Option<u64>,
    pub read: Option<f64>,
    pub write: Option<f64>,
}

impl LinuxStats {
    pub fn graphics(&self) -> String {
        let mut fields = Vec::new();
        if let Some(mhz) = self.mhz {
            fields.push(format!("{mhz:.0} MHz"));
        }
        if let Some(w) = self.watts {
            fields.push(format!("{w:.1} W"));
        }
        if let (Some(used), Some(total)) = (self.resident, self.limit) {
            fields.push(format!(
                "{} of {} resident",
                fmt_bytes(used),
                fmt_bytes(total)
            ));
        }
        if fields.is_empty() && self.gpu.is_none() {
            return "No GPU telemetry".into();
        }
        if fields.is_empty() {
            return fmt_percent(self.gpu);
        }
        fields.join("  ·  ")
    }

    fn agx(stats: &str, memory: &str) -> Self {
        let mut result = Self::default();
        let (mut sum, mut count) = (0, 0);
        for line in stats.lines().chain(memory.lines()) {
            let mut fields = line.split_whitespace();
            let Some(key) = fields.next() else { continue };
            let Some(value) = fields.next().and_then(|v| v.parse::<u64>().ok()) else {
                continue;
            };
            match key {
                "util1" | "util2" | "util3" | "util4" if value <= 100 => {
                    sum += value;
                    count += 1;
                }
                "requested_frequency_hz" => result.mhz = Some(value as f64 / 1e6),
                "power_mw" => result.watts = Some(value as f64 / 1e3),
                "user_resident" => result.resident = Some(value),
                "limit" => result.limit = Some(value),
                _ => {}
            }
        }
        if count > 0 {
            result.gpu = Some(sum as f64 / (count as f64 * 100.));
        }
        result
    }
}

#[derive(Default)]
pub struct DiskIo(Option<(u64, u64)>);

fn sectors(text: &str) -> Option<(u64, u64)> {
    let mut total = None;
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        let Some(name) = fields.nth(2) else { continue };
        let digits = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit());
        let nvme = name
            .strip_prefix("nvme")
            .and_then(|s| s.split_once('n'))
            .is_some_and(|(controller, namespace)| digits(controller) && digits(namespace));
        let scsi = name
            .strip_prefix("sd")
            .or_else(|| name.strip_prefix("vd"))
            .is_some_and(|s| !s.is_empty() && s.bytes().all(|c| c.is_ascii_lowercase()));
        if !nvme && !scsi {
            continue;
        }
        let (r, w) = total.get_or_insert((0_u64, 0_u64));
        *r = r.checked_add(fields.nth(2)?.parse().ok()?)?;
        *w = w.checked_add(fields.nth(3)?.parse().ok()?)?;
    }
    total
}

impl DiskIo {
    pub fn sample(&mut self, seconds: Option<f64>) -> LinuxStats {
        let mut stats = LinuxStats::agx(
            &fs::read_to_string("/sys/class/drm/card0/device/agx_stats").unwrap_or_default(),
            &fs::read_to_string("/sys/class/drm/card0/device/gpu_memory").unwrap_or_default(),
        );
        if stats.gpu.is_none() {
            stats.gpu = fs::read_to_string("/sys/class/drm/card0/device/gpu_busy_percent")
                .ok()
                .and_then(|s| s.trim().parse::<u32>().ok())
                .filter(|p| *p <= 100)
                .map(|p| p as f64 / 100.);
        }
        let current = fs::read_to_string("/proc/diskstats")
            .ok()
            .and_then(|s| sectors(&s));
        if let (Some((r, w)), Some((pr, pw)), Some(dt)) = (current, self.0, seconds) {
            let rate = |delta: u64| delta as f64 * 512. / dt;
            stats.read = r.checked_sub(pr).map(rate);
            stats.write = w.checked_sub(pw).map(rate);
        }
        self.0 = current;
        stats
    }
}

#[derive(Clone, Copy, Default)]
pub struct TrayReadings {
    gpu: Option<f64>,
    down: Option<f64>,
    up: Option<f64>,
}

impl TrayReadings {
    pub fn from_sample(sample: Option<&Sample>) -> Self {
        sample
            .map(|s| Self {
                gpu: s.linux.gpu,
                down: s.net_down_bps,
                up: s.net_up_bps,
            })
            .unwrap_or_default()
    }

    pub fn summary(self) -> String {
        format!(
            "GPU {}   ↓ {}   ↑ {}",
            fmt_percent(self.gpu),
            fmt_rate(self.down),
            fmt_rate(self.up)
        )
    }

    pub fn icon(self, meters: Meters) -> ksni::Icon {
        // StatusNotifier hosts reserve a square. Use the same order as the tooltip, with
        // log-scaled transfer bars so even low traffic remains visible at 1×.
        let share = |p: u32| p as f64 / 100.;
        let traffic = |bps: f64| (bps / 1024.).ln_1p() / (1e9_f64 / 1024.).ln_1p();
        let values = [
            meters.cpu.map(share),
            self.gpu,
            meters.disk.map(share),
            self.down.map(traffic),
            self.up.map(traffic),
        ];
        let mut data = vec![0; 24 * 24 * 4];
        for (i, value) in values.into_iter().enumerate() {
            let height = value
                .map(|v| (v.clamp(0., 1.) * 19.).round() as usize + 1)
                .unwrap_or(0);
            for y in 0..20 {
                let color = if y >= height {
                    [90, 160, 165, 175]
                } else if i >= 3 {
                    [255, 133, 197, 248]
                } else if height >= 18 {
                    [255, 245, 187, 95]
                } else {
                    [255, 125, 220, 157]
                };
                let start = ((21 - y) * 24 + i * 5 + 1) * 4;
                for pixel in data[start..start + 12].chunks_exact_mut(4) {
                    pixel.copy_from_slice(&color);
                }
            }
        }
        ksni::Icon {
            width: 24,
            height: 24,
            data,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn whole_disks_only_and_missing_is_not_idle() {
        assert_eq!(sectors("8 0 sda 0 0 12 0 0 0 20\n8 1 sda1 0 0 10 0 0 0 10\n259 0 nvme0n1 0 0 2 0 0 0 3\n259 1 nvme0n1p1 0 0 2 0 0 0 3"), Some((14, 23)));
        assert_eq!(sectors("7 0 loop0 0 0 10 0 0 0 10"), None);
    }
    #[test]
    fn agx_units_and_unavailable_sensors() {
        let stats = LinuxStats::agx(
            "util1 30\nutil2 50\nutil3 -1\npower_mw 1200\nrequested_frequency_hz 600000000",
            "user_resident 4000\nlimit 8000",
        );
        assert_eq!(stats.gpu, Some(0.4));
        assert_eq!(
            stats.graphics(),
            "600 MHz  ·  1.2 W  ·  4 KB of 8 KB resident"
        );
        assert_eq!(LinuxStats::agx("", "").gpu, None);
    }
}
