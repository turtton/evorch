use crate::pattern::Pattern;
use crate::schedule::ScheduleError;
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};

/// Where a series' zone came from. `UtcFallback` means the registering host's zone could
/// not be read or resolved, which a user must be told.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ZoneOrigin {
    Explicit,
    Host,
    UtcFallback,
}

impl ZoneOrigin {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Explicit => "explicit",
            Self::Host => "host",
            Self::UtcFallback => "utc_fallback",
        }
    }
}

/// The zone a weekday rule was registered with. It is saved with the series and never
/// follows later changes of the host's zone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResolvedZone {
    pub(crate) tz: Tz,
    pub origin: ZoneOrigin,
}

impl ResolvedZone {
    /// The canonical IANA name.
    pub fn name(&self) -> &'static str {
        self.tz.name()
    }

    pub(crate) fn from_saved(name: &str, origin: ZoneOrigin) -> Result<Self, ScheduleError> {
        Ok(Self {
            tz: parse_tz(name)?,
            origin,
        })
    }

    /// Resolve the zone of a rule at registration.
    ///
    /// An explicit zone that is not an IANA name is an error and never falls back. Without
    /// one, a weekday rule uses the host's zone, or UTC when the host's is unknown or not in
    /// the compiled database. An interval rule has no zone and rejects an explicit one.
    ///
    /// # Errors
    /// [`ScheduleError::InvalidZone`] or [`ScheduleError::ZoneNotApplicable`].
    pub fn resolve(
        pattern: &Pattern,
        explicit: Option<&str>,
        host: Option<&str>,
    ) -> Result<Option<Self>, ScheduleError> {
        if matches!(pattern, Pattern::Interval { .. }) {
            return match explicit {
                Some(_) => Err(ScheduleError::ZoneNotApplicable),
                None => Ok(None),
            };
        }
        if let Some(name) = explicit {
            return Ok(Some(Self {
                tz: parse_tz(name)?,
                origin: ZoneOrigin::Explicit,
            }));
        }
        Ok(Some(Self::host_default(host)))
    }

    /// The zone a weekday rule gets when it names none: the host's zone, or UTC when the
    /// host's is unknown or not in the compiled database (`ZoneOrigin::UtcFallback`).
    pub fn host_default(host: Option<&str>) -> Self {
        match host.and_then(|name| parse_tz(name).ok()) {
            Some(tz) => Self {
                tz,
                origin: ZoneOrigin::Host,
            },
            None => Self {
                tz: Tz::UTC,
                origin: ZoneOrigin::UtcFallback,
            },
        }
    }
}

fn parse_tz(name: &str) -> Result<Tz, ScheduleError> {
    name.trim()
        .parse::<Tz>()
        .map_err(|_| ScheduleError::InvalidZone(name.to_owned()))
}
