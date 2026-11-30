mod authority;
mod capture;
mod cpu_policy;
#[cfg(feature = "in-process-decode")]
mod encode;
mod extract;
mod frame_schedule;
mod join;
#[cfg(feature = "in-process-decode")]
mod libav;
#[cfg(all(windows, feature = "in-process-decode"))]
mod native_drain;
mod preview;
mod print_completions;
mod probe;
mod serve;
mod service_instance;
mod vcs;
#[cfg(all(target_os = "macos", feature = "in-process-decode"))]
mod videotoolbox;

pub use authority::*;
pub(crate) use capture::*;
pub use cpu_policy::ServiceCpuPolicy;
#[cfg(feature = "in-process-decode")]
pub(crate) use encode::*;
pub use extract::*;
pub use join::*;
pub use preview::*;
pub use print_completions::*;
pub use probe::*;
pub use serve::*;
pub use vcs::*;

use std::{fmt, str::FromStr};

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DurationOrPercent {
    Seconds(f32),
    Percent(f32),
}

impl DurationOrPercent {
    pub fn to_secs(self, total_s: f32) -> f32 {
        match self {
            Self::Seconds(s) => s,
            Self::Percent(p) => total_s * p * 0.01,
        }
    }
}

impl FromStr for DurationOrPercent {
    type Err = anyhow::Error;

    fn from_str(v: &str) -> Result<Self, Self::Err> {
        use DurationOrPercent::{Percent, Seconds};

        let v = v.trim();

        if let Some(percent) = v.strip_suffix('%') {
            return Ok(Percent(percent.parse::<f32>()?));
        }

        Ok(Seconds(humantime::parse_duration(v)?.as_secs_f32()))
    }
}

impl fmt::Display for DurationOrPercent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Seconds(s) => write!(f, "{s}s"),
            Self::Percent(p) => write!(f, "{p}%"),
        }
    }
}

impl Default for DurationOrPercent {
    fn default() -> Self {
        Self::Seconds(0.0)
    }
}

#[derive(Default, Debug, Clone, Copy, PartialEq)]
pub struct HumanDuration {
    pub seconds: f32,
}

impl FromStr for HumanDuration {
    type Err = anyhow::Error;

    fn from_str(v: &str) -> Result<Self, Self::Err> {
        Ok(Self {
            seconds: humantime::parse_duration(v.trim())?.as_secs_f32(),
        })
    }
}

impl fmt::Display for HumanDuration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}s", self.seconds)
    }
}

pub fn sh_escape(path: &std::path::Path) -> std::borrow::Cow<'_, str> {
    shell_escape::escape(path.display().to_string().into())
}

pub fn sh_escape_filename(path: &std::path::Path) -> std::borrow::Cow<'_, str> {
    let filename = path
        .file_name()
        .and_then(|f| f.to_str())
        .unwrap_or_default();
    shell_escape::escape(filename.into())
}
