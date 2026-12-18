use serde::Serialize;

use crate::{
    config::LaunchOptions,
    settings::{DEFAULT, SETTINGS, Values},
};

/// Graphics quality tiers for the Strix Halo fork.
///
/// Tiers are not hardware-gated: Strix Halo has unified memory, so all presets
/// stay selectable and default to `High`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tier {
    Low = 0,
    Medium = 1,
    High = 2,
    Ultra = 3,
}

impl Tier {
    pub const ALL: [Tier; 4] = [Tier::Low, Tier::Medium, Tier::High, Tier::Ultra];

    pub const fn id(self) -> &'static str {
        match self {
            Tier::Low => "low",
            Tier::Medium => "medium",
            Tier::High => "high",
            Tier::Ultra => "ultra",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Tier::Low => "Low",
            Tier::Medium => "Medium",
            Tier::High => "High",
            Tier::Ultra => "Ultra",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        match id {
            "low" => Some(Tier::Low),
            "medium" => Some(Tier::Medium),
            "high" => Some(Tier::High),
            "ultra" => Some(Tier::Ultra),
            _ => None,
        }
    }

    pub const fn console(self) -> &'static str {
        match self {
            Tier::Low | Tier::Medium => "series-s",
            Tier::High | Tier::Ultra => "series-x",
        }
    }

    pub const fn resolution(self) -> &'static str {
        match self {
            Tier::Low | Tier::Medium => "1920x1080",
            Tier::High => "2560x1440",
            Tier::Ultra => DEFAULT,
        }
    }

    pub const fn upscaler_mode(self) -> &'static str {
        match self {
            Tier::Low => "performance",
            Tier::Medium => "balanced",
            Tier::High | Tier::Ultra => "quality",
        }
    }

    pub const fn frame_generation(self) -> &'static str {
        match self {
            Tier::Low => "off",
            Tier::Medium | Tier::High | Tier::Ultra => "2x",
        }
    }

    pub const fn texture_detail(self) -> &'static str {
        match self {
            Tier::Low => "2 levels down",
            Tier::Medium | Tier::High | Tier::Ultra => DEFAULT,
        }
    }
}

pub const fn default_tier() -> Tier {
    Tier::High
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TierSpec {
    pub id: &'static str,
    pub label: &'static str,
    pub rank: u8,
    pub console: &'static str,
    pub resolution: &'static str,
    pub upscaler_mode: &'static str,
    pub frame_generation: &'static str,
    pub texture_detail: &'static str,
}

pub fn tier_specs() -> Vec<TierSpec> {
    Tier::ALL
        .iter()
        .map(|&tier| TierSpec {
            id: tier.id(),
            label: tier.label(),
            rank: tier as u8,
            console: tier.console(),
            resolution: tier.resolution(),
            upscaler_mode: tier.upscaler_mode(),
            frame_generation: tier.frame_generation(),
            texture_detail: tier.texture_detail(),
        })
        .collect()
}

/// Resolves the requested tier, falling back to the Strix default (`High`).
pub fn resolve_tier(requested: &str, _override_enabled: bool) -> Tier {
    Tier::from_id(requested).unwrap_or(default_tier())
}

/// Applies a tier's locked graphics & engine launch options onto `launch`.
/// Preserves non-graphics preferences (language, DualSense, auto-minimize, skip-intro, overlay HUD).
pub fn apply_to_launch(tier: Tier, launch: &mut LaunchOptions) {
    launch.graphics_preset = tier.id().to_owned();
    launch.console = tier.console().to_owned();
    launch.resolution = tier.resolution().to_owned();
    launch.rt = "hardware".to_owned();
    launch.async_compute = false;
    launch.allow_tearing = true;
    launch.vsync = false;
    launch.subrender_workers = 8;
    launch.lazy_pipelines = false;
    launch.ultrawide = false;
    launch.weather_fix = false;
    launch.stream_budget = None;
    launch.card_budget = None;
    launch.kept_mips_mb = None;
    launch.mip_bias = None;
    launch.dstorage_cache_gb = None;
}

/// Exact `settings.ini` values enforced for `tier` (every other non-launch setting is reset to `default`).
pub fn enforced_settings(tier: Tier) -> Values {
    let mut values = Values::new();
    for def in SETTINGS.iter().filter(|d| !d.at_launch() && !d.ini_only()) {
        values.insert(def.key.to_owned(), DEFAULT.to_owned());
    }
    values.insert("first_person".into(), "off".into());
    values.insert("frame_rate".into(), "60".into());
    values.insert("upscaler".into(), "fsr".into());
    values.insert("upscaler_mode".into(), tier.upscaler_mode().into());
    values.insert("frame_generation".into(), tier.frame_generation().into());
    values.insert("frame_generator".into(), "fsr".into());
    values.insert("anti_lag".into(), "off".into());
    values.insert("texture_detail".into(), tier.texture_detail().into());
    values
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_tier_is_high_and_tiers_are_not_hardware_gated() {
        assert_eq!(default_tier(), Tier::High);
        assert_eq!(resolve_tier("", false), Tier::High);
        assert_eq!(resolve_tier("ultra", false), Tier::Ultra);
        assert_eq!(resolve_tier("low", false), Tier::Low);
        assert_eq!(resolve_tier("unknown", true), Tier::High);
    }

    #[test]
    fn enforced_settings_match_baseline_for_ultra() {
        let vals = enforced_settings(Tier::Ultra);
        assert_eq!(vals.get("frame_rate").map(String::as_str), Some("60"));
        assert_eq!(vals.get("upscaler").map(String::as_str), Some("fsr"));
        assert_eq!(vals.get("upscaler_mode").map(String::as_str), Some("quality"));
        assert_eq!(vals.get("frame_generation").map(String::as_str), Some("2x"));
        assert_eq!(vals.get("frame_generator").map(String::as_str), Some("fsr"));
        assert_eq!(vals.get("anti_lag").map(String::as_str), Some("off"));
        assert_eq!(vals.get("texture_detail").map(String::as_str), Some("default"));
    }
}
