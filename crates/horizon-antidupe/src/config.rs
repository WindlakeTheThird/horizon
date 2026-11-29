use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    #[default]
    Alert,
    Enforce,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Track {
    #[default]
    Unstackable,
    Valuables,
    All,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub enabled: bool,
    pub mode: Mode,
    pub track: Track,
    pub watched: Vec<String>,
    pub instance: u16,
    pub alerts: bool,
    pub alert_level: u8,
    pub log: String,
    pub flush_ms: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: Mode::Alert,
            track: Track::Unstackable,
            watched: [
                "minecraft:diamond",
                "minecraft:diamond_ore",
                "minecraft:deepslate_diamond_ore",
                "minecraft:diamond_block",
                "minecraft:ancient_debris",
                "minecraft:netherite_scrap",
                "minecraft:netherite_ingot",
                "minecraft:netherite_block",
                "minecraft:emerald_block",
                "minecraft:beacon",
                "minecraft:nether_star",
                "minecraft:enchanted_golden_apple",
                "minecraft:shulker_shell",
            ]
            .into_iter()
            .map(String::from)
            .collect(),
            instance: 0,
            alerts: true,
            alert_level: 2,
            log: "logs/antidupe.log".into(),
            flush_ms: 1000,
        }
    }
}

impl Config {
    pub fn is_default(&self) -> bool {
        self == &Self::default()
    }

    pub fn check(&self) -> Result<(), String> {
        if self.mode == Mode::Enforce {
            return Err(
                "antidupe.mode = \"enforce\" is unavailable in Phase 1; use \"alert\"".into(),
            );
        }
        if self.instance >= 4096 {
            return Err("antidupe.instance must be from 0 to 4095".into());
        }
        if self.flush_ms == 0 {
            return Err("antidupe.flush_ms must be above zero".into());
        }
        if Path::new(&self.log).has_root()
            || self.log.contains(':')
            || self.log.split(['/', '\\']).any(|part| part == "..")
        {
            return Err("antidupe.log must be a relative path inside the server folder".into());
        }
        Ok(())
    }
}

pub fn parse_section(server_toml: &str) -> Result<Config, String> {
    #[derive(Deserialize)]
    struct Server {
        #[serde(default)]
        antidupe: Config,
    }

    let server: Server = toml::from_str(server_toml).map_err(|err| err.to_string())?;
    server.antidupe.check()?;
    Ok(server.antidupe)
}
