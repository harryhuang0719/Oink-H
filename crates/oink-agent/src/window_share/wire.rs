//! Bounded control data only; captured frames never use the Oink control stream.
use oink_foundation::window_share::*;
use oink_protocol::v1::{self, Message, RawValue, dto, schema::WireDto};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Action {
    /// Windows asks the paired Mac for a blank extended display. The source
    /// selects and owns the screen and decides whether access is permitted.
    RequestDisplay {
        id: String,
    },
    Offer {
        id: String,
        window: WindowInfo,
        geometry: WindowGeometry,
        sdp: String,
    },
    Answer {
        id: String,
        sdp: String,
    },
    Geometry {
        id: String,
        geometry: WindowGeometry,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source_display_key: Option<String>,
    },
    /// Source → viewer: an idempotent action on an existing viewer, not a
    /// request to start capture or permission to create a new native window.
    Control {
        id: String,
        command: DisplayCommand,
    },
    /// Viewer → source: observed window state, never inferred from focus.
    ViewerState {
        id: String,
        visible: bool,
        resolution: DisplayResolution,
    },
    /// Source → viewer, once the offer has been answered. The viewer verifies
    /// this against its own single native monitor before changing routing.
    Dock {
        id: String,
        viewer_display: String,
    },
    /// Optional observations only. No window handles, timestamps or input commands.
    Encoder {
        id: String,
        sample: EncoderSample,
    },
    Playback {
        id: String,
        sample: ViewerSample,
    },
    /// These never create a session. Both existing owners must acknowledge
    /// the replacement generation on the authenticated direct link.
    Rejoin {
        id: String,
        epoch: u32,
    },
    /// Viewer → source only, in response to the source's current Rejoin. Not
    /// interchangeable with observing the peer's independent loss notification.
    RejoinAck {
        id: String,
        epoch: u32,
    },
    Reoffer {
        id: String,
        epoch: u32,
        geometry: WindowGeometry,
        sdp: String,
    },
    Reanswer {
        id: String,
        epoch: u32,
        sdp: String,
    },
    Trace {
        id: String,
        revision: u64,
        trace: super::timing::Trace,
    },
    /// Viewer → source: the picture area the extended display should match.
    ViewerSize {
        id: String,
        size: ViewerSize,
    },
    Input {
        input: WindowInput,
    },
    Close {
        id: String,
        reason: Option<String>,
    },
}
impl Action {
    pub(crate) fn id(&self) -> &str {
        match self {
            Self::RequestDisplay { id }
            | Self::Offer { id, .. }
            | Self::Answer { id, .. }
            | Self::Geometry { id, .. }
            | Self::Control { id, .. }
            | Self::ViewerState { id, .. }
            | Self::Encoder { id, .. }
            | Self::Playback { id, .. }
            | Self::Rejoin { id, .. }
            | Self::RejoinAck { id, .. }
            | Self::Reoffer { id, .. }
            | Self::Reanswer { id, .. }
            | Self::Trace { id, .. }
            | Self::Dock { id, .. }
            | Self::ViewerSize { id, .. }
            | Self::Close { id, .. } => id,
            Self::Input { input } => &input.session_id,
        }
    }
    pub(crate) fn measurement(&self) -> bool {
        matches!(self, Self::Encoder { .. } | Self::Playback { .. } | Self::Trace { .. })
    }
    pub(crate) fn valid(&self) -> bool {
        valid_session_id(self.id())
            && match self {
                Self::RequestDisplay { .. } | Self::Control { .. } | Self::ViewerState { .. } => true,
                Self::Dock { viewer_display, .. } => {
                    !viewer_display.trim().is_empty() && viewer_display.len() <= 512 && !viewer_display.contains('\0')
                }
                Self::Offer {
                    window, geometry, sdp, ..
                } => window.valid() && geometry.valid() && valid_sdp(sdp),
                Self::Answer { sdp, .. } => valid_sdp(sdp),
                Self::Rejoin { epoch, .. } | Self::RejoinAck { epoch, .. } => *epoch > 1,
                Self::Reoffer {
                    epoch, geometry, sdp, ..
                } => *epoch > 1 && geometry.valid() && geometry.rtp_timestamp.is_none() && valid_sdp(sdp),
                Self::Reanswer { epoch, sdp, .. } => *epoch > 1 && valid_sdp(sdp),
                Self::Trace { revision, trace, .. } => *revision > 0 && trace.valid(),
                Self::Geometry {
                    geometry,
                    source_display_key,
                    ..
                } => geometry.valid() && source_display_key.as_deref().is_none_or(valid_source_display_key),
                Self::Encoder { sample, .. } => sample.valid(),
                Self::Playback { sample, .. } => sample.valid(),
                Self::ViewerSize { size, .. } => size.valid(),
                Self::Input { input } => input.valid(),
                Self::Close { reason, .. } => reason.as_ref().is_none_or(|r| r.len() <= 1024),
            }
    }
}
pub(crate) fn valid_sdp(s: &str) -> bool {
    s.starts_with("v=0") && s.len() <= MAX_SDP_BYTES && !s.as_bytes().contains(&0)
}
pub(crate) fn encode(action: &Action) -> v1::Result<Message> {
    if !action.valid() {
        return Err(v1::ErrorCode::UnsupportedValue.into());
    }
    let payload = serde_json::to_vec(action).map_err(|_| v1::Error::from(v1::ErrorCode::UnsupportedValue))?;
    Ok(Message::WindowShareRecord(dto::WindowShareRecord::from_raw(
        [(1, RawValue::Bytes(payload))].into(),
    )?))
}
pub(crate) fn decode(message: Message) -> v1::Result<Action> {
    let Message::WindowShareRecord(record) = message else {
        return Err(v1::ErrorCode::InvalidChannel.into());
    };
    let action: Action =
        serde_json::from_slice(&record.payload()?.0).map_err(|_| v1::Error::from(v1::ErrorCode::UnsupportedValue))?;
    if !action.valid() {
        return Err(v1::ErrorCode::UnsupportedValue.into());
    }
    Ok(action)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn recovery_cannot_alias_an_initial_offer_or_reuse_an_old_picture_anchor() {
        let id = "c".repeat(32);
        let geometry = WindowGeometry {
            revision: 3,
            rtp_timestamp: None,
            rect: WindowRect {
                x: -1440.,
                y: 0.,
                width: 1440.,
                height: 900.,
            },
            width: 2880,
            height: 1800,
        };
        for action in [
            Action::Rejoin {
                id: id.clone(),
                epoch: 2,
            },
            Action::RejoinAck {
                id: id.clone(),
                epoch: 2,
            },
            Action::Reoffer {
                id: id.clone(),
                epoch: 2,
                geometry,
                sdp: "v=0".into(),
            },
            Action::Reanswer {
                id: id.clone(),
                epoch: 2,
                sdp: "v=0".into(),
            },
        ] {
            assert_eq!(decode(encode(&action).unwrap()).unwrap(), action);
        }
        for epoch in [0, 1] {
            assert!(encode(&Action::Rejoin { id: id.clone(), epoch }).is_err());
            assert!(encode(&Action::RejoinAck { id: id.clone(), epoch }).is_err());
        }
        assert!(
            encode(&Action::Reoffer {
                id: id.clone(),
                epoch: 2,
                geometry: WindowGeometry {
                    rtp_timestamp: Some(100),
                    ..geometry
                },
                sdp: "v=0".into()
            })
            .is_err()
        );
        assert!(
            encode(&Action::Reanswer {
                id,
                epoch: 2,
                sdp: "arbitrary".into()
            })
            .is_err()
        );
        assert!(!v1::registry::BASELINE.contains(&CONTINUITY_CAPABILITY));
        assert!(!v1::registry::BASELINE.contains(&REJOIN_ACK_CAPABILITY));
        assert!(!v1::registry::BASELINE.contains(&TIMING_DIAGNOSTICS_CAPABILITY));
    }

    #[test]
    fn display_measurements_are_bounded_and_never_grant_window_control() {
        let id = "8".repeat(32);
        let playback = ViewerSample {
            revision: 3,
            presented_fps_x10: 596,
            decode_us: Some(4770),
            ..Default::default()
        };
        let encoder = EncoderSample {
            revision: 3,
            sent_fps_x10: 600,
            target_fps: 60,
            encode_us: None,
            reason: DisplayPace::Network,
            ..Default::default()
        };
        for action in [
            Action::Encoder {
                id: id.clone(),
                sample: encoder,
            },
            Action::Playback {
                id: id.clone(),
                sample: playback,
            },
        ] {
            assert_eq!(decode(encode(&action).unwrap()).unwrap(), action);
            let mut obj = serde_json::to_value(action).unwrap();
            obj["sample"]["window_id"] = 4.into();
            assert!(serde_json::from_value::<Action>(obj).is_err());
        }
        assert!(
            encode(&Action::Playback {
                id: id.clone(),
                sample: ViewerSample {
                    revision: 0,
                    ..playback
                }
            })
            .is_err()
        );
        assert!(
            encode(&Action::Encoder {
                id: id.clone(),
                sample: EncoderSample {
                    target_fps: 9999,
                    ..encoder
                }
            })
            .is_err()
        );
        assert!(
            encode(&Action::Playback {
                id: id.clone(),
                sample: ViewerSample {
                    present_us: Some(u32::MAX),
                    ..playback
                }
            })
            .is_err()
        );
        for kind in ["window_move_active", "window_snap_active", "window_scenes"] {
            assert!(serde_json::from_value::<Action>(serde_json::json!({"kind":kind,"id":id})).is_err());
        }
        for command in [
            serde_json::json!({"kind":"snap","tile":"left"}),
            serde_json::json!({"kind":"apply","id":id}),
        ] {
            assert!(serde_json::from_value::<DisplayCommand>(command).is_err());
        }
    }

    #[test]
    fn delivery_is_an_optional_strict_extension_of_the_playback_record() {
        assert!(v1::registry::CAPABILITIES.contains(&DELIVERY_CAPABILITY));
        assert!(!v1::registry::BASELINE.contains(&DELIVERY_CAPABILITY));
        let legacy = serde_json::json!({
            "kind": "playback", "id": "b".repeat(32),
            "sample": {
                "revision": 2, "presented_fps_x10": 585, "decode_us": 300,
                "present_us": 3100, "receive_to_present_us": 6000, "dropped": 2, "overloaded": false
            }
        });
        let mut action: Action = serde_json::from_value(legacy.clone()).unwrap();
        assert_eq!(serde_json::to_value(&action).unwrap(), legacy);
        let Action::Playback { sample, .. } = &mut action else {
            unreachable!()
        };
        sample.delivery = Some(DeliverySample {
            receive_us: Some(2100),
            queue_us: Some(0),
            queue_max_us: Some(0),
            superseded: 2,
            refresh_hz: None,
        });
        assert_eq!(decode(encode(&action).unwrap()).unwrap(), action);
        for (key, value) in [
            ("screen_id", 4.into()),
            ("superseded", 3.into()),
            ("superseded", (-1).into()),
            ("superseded", serde_json::Value::Null),
            ("queue_us", 1.into()),
            ("queue_max_us", serde_json::Value::Null),
            ("receive_us", 60_000_001.into()),
            ("refresh_hz", 0.into()),
        ] {
            let mut obj = serde_json::to_value(&action).unwrap();
            obj["sample"]["delivery"][key] = value;
            let bytes = serde_json::to_vec(&obj).unwrap();
            let record = dto::WindowShareRecord::from_raw([(1, RawValue::Bytes(bytes))].into()).unwrap();
            assert!(decode(Message::WindowShareRecord(record)).is_err(), "{key}");
        }
        let Action::Playback { sample, .. } = &mut action else {
            unreachable!()
        };
        sample.dropped = 1;
        assert!(encode(&action).is_err());
    }

    #[test]
    fn capture_is_an_optional_strict_extension_of_the_encoder_record() {
        assert!(v1::registry::CAPABILITIES.contains(&CAPTURE_CADENCE_CAPABILITY));
        assert!(!v1::registry::BASELINE.contains(&CAPTURE_CADENCE_CAPABILITY));
        let legacy = serde_json::json!({
            "kind": "encoder", "id": "a".repeat(32),
            "sample": {
                "revision": 3, "sent_fps_x10": 590, "target_fps": 60,
                "encode_us": null, "bitrate_kbps": 14000, "reason": "steady"
            }
        });
        let mut action: Action = serde_json::from_value(legacy.clone()).unwrap();
        assert_eq!(serde_json::to_value(&action).unwrap(), legacy);
        let Action::Encoder { sample, .. } = &mut action else {
            unreachable!()
        };
        sample.capture = Some(CaptureSample {
            panel_hz: Some(60),
            fresh_fps_x10: 601,
            submitted_fps_x10: 585,
            repeat_fps_x10: 5,
            interval_us: Some(16_667),
            intervals: 60,
            gaps_over_25ms: 2,
            callback_us: Some(3100),
        });
        assert_eq!(decode(encode(&action).unwrap()).unwrap(), action);
        for (key, value) in [
            ("window_id", 42.into()),
            ("gaps_over_25ms", 61.into()),
            ("interval_us", serde_json::Value::Null),
            ("fresh_fps_x10", (-1).into()),
        ] {
            let mut obj = serde_json::to_value(&action).unwrap();
            obj["sample"]["capture"][key] = value;
            let bytes = serde_json::to_vec(&obj).unwrap();
            let record = dto::WindowShareRecord::from_raw([(1, RawValue::Bytes(bytes))].into()).unwrap();
            assert!(decode(Message::WindowShareRecord(record)).is_err(), "{key}");
        }
        let Action::Encoder { sample, .. } = &mut action else {
            unreachable!()
        };
        sample.capture.as_mut().unwrap().intervals = 0;
        assert!(encode(&action).is_err());
    }

    #[test]
    fn workspace_messages_are_bounded_and_cannot_carry_an_untyped_command() {
        let id = "a".repeat(32);
        for action in [
            Action::Control {
                id: id.clone(),
                command: DisplayCommand::Show { visible: false },
            },
            Action::Control {
                id: id.clone(),
                command: DisplayCommand::Resolution {
                    resolution: DisplayResolution::Fixed1800p,
                },
            },
            Action::ViewerState {
                id: id.clone(),
                visible: true,
                resolution: DisplayResolution::Follow,
            },
            Action::Dock {
                id: id.clone(),
                viewer_display: "d".repeat(512),
            },
        ] {
            assert_eq!(decode(encode(&action).unwrap()).unwrap(), action);
        }
        for viewer_display in [" ".into(), "a\0b".into(), "d".repeat(513)] {
            assert!(
                encode(&Action::Dock {
                    id: id.clone(),
                    viewer_display
                })
                .is_err()
            );
        }
        for command in [
            serde_json::json!({"kind":"show","visible":true,"peer":"not-this-session"}),
            serde_json::json!({"kind":"resolution","resolution":"fixed_8k"}),
            serde_json::json!({"kind":"open"}),
        ] {
            assert!(
                serde_json::from_value::<Action>(serde_json::json!({"kind":"control","id":id,"command":command}))
                    .is_err()
            );
        }
    }

    #[test]
    fn display_requests_carry_only_a_session_id_and_never_select_a_source_display() {
        let action = Action::RequestDisplay { id: "a".repeat(32) };
        assert_eq!(decode(encode(&action).unwrap()).unwrap(), action);
        let mut value = serde_json::to_value(action).unwrap();
        value["source_display_key"] = serde_json::json!("external");
        assert!(serde_json::from_value::<Action>(value).is_err());
        assert!(
            encode(&Action::RequestDisplay {
                id: "../request".into()
            })
            .is_err()
        );
        assert!(!v1::registry::BASELINE.contains(&DISPLAY_REQUEST_CAPABILITY));
        assert!(v1::registry::CAPABILITIES.contains(&DISPLAY_REQUEST_CAPABILITY));
    }

    #[test]
    fn geometry_keeps_legacy_shape_and_rejects_surrogate_display_keys() {
        let geometry = WindowGeometry {
            revision: 1,
            rtp_timestamp: None,
            rect: WindowRect {
                x: 10.,
                y: -10.,
                width: 640.,
                height: 480.,
            },
            width: 640,
            height: 480,
        };
        let action = |key: Option<&str>| Action::Geometry {
            id: "0123456789abcdef0123456789abcdef".into(),
            geometry,
            source_display_key: key.map(str::to_owned),
        };
        let legacy = serde_json::to_value(action(None)).unwrap();
        assert!(legacy.get("source_display_key").is_none());
        assert_eq!(serde_json::from_value::<Action>(legacy).unwrap(), action(None));
        let modern = action(Some("12345678-90aB-Cdef-0123-456789ABCDEF"));
        assert_eq!(decode(encode(&modern).unwrap()).unwrap(), modern);
        for invalid in [
            "",
            "42",
            "10,-10",
            "Extended display",
            "00000000-0000-0000-0000-000000000000",
            "12345678-90ab-cdef-0123-456789ABCDEG",
            "0123456789abcdef0123456789abcdef",
        ] {
            assert!(encode(&action(Some(invalid))).is_err());
        }
    }

    #[test]
    fn window_share_requires_its_optional_capability_without_expanding_baseline() {
        use v1::{
            admission::{Agreement, Context, Phase},
            registry::Transport,
        };
        assert!(!v1::registry::BASELINE.contains(&oink_foundation::window_share::CAPABILITY));
        let action = Action::Close {
            id: "0123456789abcdef0123456789abcdef".into(),
            reason: None,
        };
        let bytes = v1::frame::encode(&encode(&action).unwrap(), v1::limits::RELIABLE_FRAME).unwrap();
        let baseline = Agreement::new(v1::registry::BASELINE.iter().map(|s| s.to_string())).unwrap();
        let context = Context {
            kind: 16,
            transport: Transport::Reliable,
            phase: Phase::Member,
            agreement: &baseline,
            direct: true,
            old_member_lane: false,
        };
        assert!(
            context
                .decode(v1::frame::OpaqueFrame::parse_exact(&bytes, v1::limits::RELIABLE_FRAME).unwrap())
                .is_err()
        );
        let modern = Agreement::new(
            v1::registry::BASELINE
                .iter()
                .map(|s| s.to_string())
                .chain([oink_foundation::window_share::CAPABILITY.to_string()]),
        )
        .unwrap();
        let context = Context {
            agreement: &modern,
            ..context
        };
        assert!(
            context
                .decode(v1::frame::OpaqueFrame::parse_exact(&bytes, v1::limits::RELIABLE_FRAME).unwrap())
                .is_ok()
        );
    }
    #[test]
    fn rejected_envelopes_never_reach_session_owners() {
        let action = Action::Close {
            id: "../viewer".into(),
            reason: None,
        };
        assert!(encode(&action).is_err());
        let action = Action::Answer {
            id: "0123456789abcdef0123456789abcdef".into(),
            sdp: "v=0\r\n".repeat(2000),
        };
        assert!(encode(&action).is_err());
    }
    #[test]
    fn viewer_size_roundtrips_and_rejects_unbounded_values() {
        let action = Action::ViewerSize {
            id: "0123456789abcdef0123456789abcdef".into(),
            size: ViewerSize {
                width: 2560,
                height: 1440,
                scale: 1.5,
                refresh_hz: 144,
            },
        };
        let bytes = v1::frame::encode(&encode(&action).unwrap(), v1::limits::RELIABLE_FRAME).unwrap();
        let decoded = v1::frame::OpaqueFrame::parse_exact(&bytes, v1::limits::RELIABLE_FRAME)
            .unwrap()
            .decode()
            .unwrap();
        assert_eq!(decode(decoded).unwrap(), action);
        let invalid = Action::ViewerSize {
            id: "0123456789abcdef0123456789abcdef".into(),
            size: ViewerSize {
                width: 0,
                height: 1440,
                scale: 1.5,
                refresh_hz: 144,
            },
        };
        assert!(encode(&invalid).is_err());
    }
    #[test]
    fn bounded_control_roundtrips_without_video_payload() {
        let action = Action::Close {
            id: "0123456789abcdef0123456789abcdef".into(),
            reason: Some("closed".into()),
        };
        let bytes = v1::frame::encode(&encode(&action).unwrap(), v1::limits::RELIABLE_FRAME).unwrap();
        let decoded = v1::frame::OpaqueFrame::parse_exact(&bytes, v1::limits::RELIABLE_FRAME)
            .unwrap()
            .decode()
            .unwrap();
        assert_eq!(decode(decoded).unwrap(), action);
    }
}
