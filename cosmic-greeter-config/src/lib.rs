// Copyright 2024 System76 <info@system76.com>
// SPDX-License-Identifier: GPL-3.0-only

pub mod user;

use cosmic_config::CosmicConfigEntry;
use cosmic_config::cosmic_config_derive::CosmicConfigEntry;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::num::NonZeroU32;

pub const APP_ID: &str = "com.system76.CosmicGreeter";
pub const CONFIG_VERSION: u64 = 1;

pub const DEFAULT_FINGERPRINT_UNLOCK: bool = true;
pub const DEFAULT_FINGERPRINT_MAX_TRIES: u32 = 3;

const fn default_fingerprint_unlock() -> bool {
    DEFAULT_FINGERPRINT_UNLOCK
}

const fn default_fingerprint_max_tries() -> u32 {
    DEFAULT_FINGERPRINT_MAX_TRIES
}

#[derive(Debug, Clone, PartialEq, CosmicConfigEntry, Deserialize, Serialize)]
#[version = 1]
#[id = "com.system76.CosmicGreeter"]
pub struct Config {
    #[serde(skip_serializing_if = "HashMap::is_empty")]
    pub users: HashMap<NonZeroU32, user::UserState>,
    pub last_user: Option<NonZeroU32>,
    #[serde(default = "default_fingerprint_unlock")]
    pub fingerprint_unlock: bool,
    #[serde(default = "default_fingerprint_max_tries")]
    pub fingerprint_max_tries: u32,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            users: HashMap::new(),
            last_user: None,
            fingerprint_unlock: DEFAULT_FINGERPRINT_UNLOCK,
            fingerprint_max_tries: DEFAULT_FINGERPRINT_MAX_TRIES,
        }
    }
}

impl Config {
    pub fn load() -> (Self, Option<cosmic_config::Config>) {
        crate::load()
    }
}

pub(crate) fn load<C>() -> (C, Option<cosmic_config::Config>)
where
    C: Default + CosmicConfigEntry,
{
    match cosmic_config::Config::new(APP_ID, CONFIG_VERSION) {
        Ok(handler) => {
            let config = C::get_entry(&handler)
                .inspect_err(|(errors, _)| {
                    for err in errors.iter().filter(|err| err.is_err()) {
                        tracing::error!("{err}")
                    }
                })
                .unwrap_or_else(|(_, config)| config);
            (config, Some(handler))
        }
        Err(e) => {
            tracing::error!("Failed to get settings for `{APP_ID}` (v {CONFIG_VERSION}): {e:?}");
            (C::default(), None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_enable_fingerprint_with_three_tries() {
        let cfg = Config::default();
        assert!(cfg.fingerprint_unlock);
        assert_eq!(cfg.fingerprint_max_tries, 3);
    }

    #[test]
    fn legacy_ron_without_fingerprint_fields_uses_defaults() {
        let legacy = "(users: {}, last_user: None)";
        let cfg: Config = ron::from_str(legacy).expect("legacy config should deserialize");
        assert!(cfg.fingerprint_unlock);
        assert_eq!(cfg.fingerprint_max_tries, 3);
    }
}
