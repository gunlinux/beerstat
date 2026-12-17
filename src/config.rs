use std::env;

const DEFAULT_NATS_URL: &str = "nats://app:password@localhost:4222";
const DEFAULT_DONATE_URL: &str = "http://127.0.0.1:6016/donate";
const DEFAULT_TWITCH_SUBJECT: &str = "twitch.out";
const DEFAULT_TWITCH_ADMIN: &str = "gunlinux";

#[derive(Debug, Clone)]
pub struct Config {
    pub nats_url: String,
    pub donate_url: String,
    /// Subject the Twitch chat sender consumes; defaults to `twitch.out`.
    /// `None` disables donation announcements.
    pub twitch_subject: Option<String>,
    /// Twitch account pinged in the announcement.
    pub twitch_admin: String,
}

impl Config {
    pub fn from_env() -> Self {
        Self {
            nats_url: env_or("NATS_URL", DEFAULT_NATS_URL),
            donate_url: env_or("BEER_URL", DEFAULT_DONATE_URL),
            twitch_subject: optional_name(env::var("TWITCH_OUT").ok(), DEFAULT_TWITCH_SUBJECT),
            twitch_admin: env_or("TWITCH_ADMIN", DEFAULT_TWITCH_ADMIN),
        }
    }
}

fn env_or(key: &str, default: &str) -> String {
    env::var(key).unwrap_or_else(|_| default.to_string())
}

/// An unset variable means `default`; an explicit empty value or
/// `-`/`off`/`none` disables the feature.
fn optional_name(value: Option<String>, default: &str) -> Option<String> {
    let value = value.map_or_else(|| default.to_string(), |value| value.trim().to_string());
    (!is_disabled(&value)).then_some(value)
}

fn is_disabled(value: &str) -> bool {
    value.is_empty()
        || value == "-"
        || value.eq_ignore_ascii_case("off")
        || value.eq_ignore_ascii_case("none")
}

#[cfg(test)]
mod tests {
    use super::Config;
    use std::env;

    #[test]
    fn config_env_behaviour() {
        // SAFETY: this test is the only one touching these variables.
        unsafe {
            env::remove_var("NATS_URL");
            env::remove_var("TWITCH_OUT");
        }
        let config = Config::from_env();
        assert_eq!(config.nats_url, "nats://app:password@localhost:4222");
        assert_eq!(config.twitch_subject.as_deref(), Some("twitch.out"));

        // SAFETY: this test is the only one touching these variables.
        unsafe {
            env::set_var("NATS_URL", "nats://test:4222");
            env::set_var("TWITCH_OUT", "chat");
        }
        let config = Config::from_env();
        assert_eq!(config.nats_url, "nats://test:4222");
        assert_eq!(config.twitch_subject.as_deref(), Some("chat"));

        for value in ["", "  ", "-", "off", "NONE"] {
            // SAFETY: this test is the only one touching these variables.
            unsafe { env::set_var("TWITCH_OUT", value) };
            assert_eq!(Config::from_env().twitch_subject, None);
        }
        // SAFETY: this test is the only one touching these variables.
        unsafe {
            env::remove_var("NATS_URL");
            env::remove_var("TWITCH_OUT");
        }
    }
}
