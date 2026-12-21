//! The two forms of the queue message: every upcoming track, ten to a page
//! (`full`), or a short summary of whose turn comes when (`collapsed`).

use std::{fmt, str::FromStr};

/// Which form a queue message is drawn in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum QueueForm {
    /// The tracks, ten to a page.
    #[default]
    Full,
    /// The summary: what plays next, whose turn it is, how long is left.
    Collapsed,
}

impl fmt::Display for QueueForm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Full => "full",
            Self::Collapsed => "collapsed",
        })
    }
}

impl FromStr for QueueForm {
    /// Names the value that was not a form.
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "full" => Ok(Self::Full),
            "collapsed" => Ok(Self::Collapsed),
            other => Err(format!("unknown queue view {other:?}")),
        }
    }
}

/// The environment variable that sets the default queue form.
pub const QUEUE_VIEW_ENV: &str = "QUEUE_VIEW";

/// The form a guild without a setting starts its queue messages in, from
/// `QUEUE_VIEW` as `env` reads it. Unset is `full`; a value that is not a form
/// is `full` too, with a warning. Call it once at startup.
#[must_use]
pub fn default_queue_form_from(env: impl Fn(&str) -> Option<String>) -> QueueForm {
    let Some(raw) = env(QUEUE_VIEW_ENV) else {
        return QueueForm::default();
    };
    raw.trim()
        .to_ascii_lowercase()
        .parse()
        .unwrap_or_else(|error| {
            tracing::warn!("{QUEUE_VIEW_ENV}: {error}; using full");
            QueueForm::default()
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_of(value: Option<&'static str>) -> impl Fn(&str) -> Option<String> {
        move |key| {
            assert_eq!(key, QUEUE_VIEW_ENV);
            value.map(str::to_owned)
        }
    }

    #[test]
    fn both_values_round_trip() {
        for form in [QueueForm::Full, QueueForm::Collapsed] {
            assert_eq!(form.to_string().parse(), Ok(form));
        }
        assert_eq!(QueueForm::Full.to_string(), "full");
        assert_eq!(QueueForm::Collapsed.to_string(), "collapsed");
    }

    #[test]
    fn a_bad_value_is_named_in_the_error() {
        let error = "nope".parse::<QueueForm>().unwrap_err();
        assert!(error.contains("nope"), "{error}");
    }

    #[test]
    fn the_default_comes_from_the_environment() {
        assert_eq!(default_queue_form_from(env_of(None)), QueueForm::Full);
        assert_eq!(
            default_queue_form_from(env_of(Some(" Collapsed "))),
            QueueForm::Collapsed
        );
        assert_eq!(
            default_queue_form_from(env_of(Some("nope"))),
            QueueForm::Full
        );
        assert_eq!(default_queue_form_from(env_of(Some(""))), QueueForm::Full);
    }
}
