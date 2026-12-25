//! Video codec identifier shared across encoder backends and the WebRTC layer.

use serde::{Deserialize, Serialize};

/// Supported video codecs for encoding and WebRTC negotiation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum VideoCodec {
    #[default]
    H264,
    H265,
    Vp9,
    Av1,
}

impl std::fmt::Display for VideoCodec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::H264 => write!(f, "h264"),
            Self::H265 => write!(f, "h265"),
            Self::Vp9 => write!(f, "vp9"),
            Self::Av1 => write!(f, "av1"),
        }
    }
}

impl std::str::FromStr for VideoCodec {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "h264" => Ok(Self::H264),
            "h265" | "hevc" => Ok(Self::H265),
            "vp9" => Ok(Self::Vp9),
            "av1" => Ok(Self::Av1),
            other => Err(format!(
                "unknown codec {other:?}; expected h264, h265, vp9, or av1"
            )),
        }
    }
}

#[cfg(test)]
// Test code may use unwrap/expect freely — a failed assertion should panic.
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn display_renames_to_lowercase() {
        assert_eq!(VideoCodec::H264.to_string(), "h264");
        assert_eq!(VideoCodec::H265.to_string(), "h265");
        assert_eq!(VideoCodec::Vp9.to_string(), "vp9");
        assert_eq!(VideoCodec::Av1.to_string(), "av1");
    }

    #[test]
    fn from_str_accepts_all_names() {
        assert_eq!("h264".parse::<VideoCodec>().unwrap(), VideoCodec::H264);
        assert_eq!("h265".parse::<VideoCodec>().unwrap(), VideoCodec::H265);
        // hevc is an alias for h265.
        assert_eq!("hevc".parse::<VideoCodec>().unwrap(), VideoCodec::H265);
        assert_eq!("vp9".parse::<VideoCodec>().unwrap(), VideoCodec::Vp9);
        assert_eq!("av1".parse::<VideoCodec>().unwrap(), VideoCodec::Av1);
    }

    #[test]
    fn from_str_is_case_insensitive() {
        assert_eq!("H264".parse::<VideoCodec>().unwrap(), VideoCodec::H264);
        assert_eq!("VP9".parse::<VideoCodec>().unwrap(), VideoCodec::Vp9);
    }

    #[test]
    fn from_str_rejects_unknown() {
        let err = "av2".parse::<VideoCodec>().unwrap_err();
        assert!(err.contains("unknown codec"));
    }

    #[test]
    fn default_is_h264() {
        assert_eq!(VideoCodec::default(), VideoCodec::H264);
    }

    #[test]
    fn serde_round_trips_lowercase() {
        let json = serde_json::to_string(&VideoCodec::Av1).unwrap();
        assert_eq!(json, "\"av1\"");
        let back: VideoCodec = serde_json::from_str(&json).unwrap();
        assert_eq!(back, VideoCodec::Av1);
    }
}
