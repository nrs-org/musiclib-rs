//! YouTube embed and history preferences shared through the library snapshot.

use super::Core;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tracing::warn;

pub const PATH: &str = "/api/youtube/playback";
/// The `setting` holding the `Mode`.
pub const SETTING: &str = "youtube_playback";

/// Whether the embed plays signed in, and whether plays are reported to
/// the account's histories.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    SignedOut,
    SignedOutHistory,
    /// How the player worked before it reported history.
    #[default]
    SignedIn,
    SignedInHistory,
}

impl Mode {
    fn signed_in(self) -> bool {
        matches!(self, Self::SignedIn | Self::SignedInHistory)
    }

    pub fn history(self) -> bool {
        matches!(self, Self::SignedOutHistory | Self::SignedInHistory)
    }

    /// The edge uses the snapshot's embed login preference. Only the PC
    /// can contact the helper to send server-side history.
    pub fn on_edge(self) -> Self {
        if self.signed_in() {
            Self::SignedIn
        } else {
            Self::SignedOut
        }
    }

    pub fn name(self) -> String {
        serde_json::to_value(self)
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .expect("a unit variant serializes to its name")
    }

    pub fn answer(self) -> Value {
        json!({ "mode": self, "signed_in": self.signed_in(), "history": self.history() })
    }
}

pub async fn mode(state: &Core) -> Mode {
    match state.db.setting(SETTING).await {
        Ok(Some(value)) => serde_json::from_value(Value::String(value)).unwrap_or_default(),
        Ok(None) => Mode::default(),
        Err(e) => {
            warn!("reading the {SETTING} setting: {e}");
            Mode::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modes_round_trip_by_name_and_say_what_they_do() {
        for (name, signed_in, history) in [
            ("signed_out", false, false),
            ("signed_out_history", false, true),
            ("signed_in", true, false),
            ("signed_in_history", true, true),
        ] {
            let mode: Mode = serde_json::from_value(Value::String(name.into())).unwrap();
            assert_eq!(mode.name(), name);
            assert_eq!(mode.on_edge().signed_in(), signed_in);
            assert!(!mode.on_edge().history());
            assert_eq!((mode.signed_in(), mode.history()), (signed_in, history));
        }
        assert_eq!(Mode::default(), Mode::SignedIn);
    }
}
