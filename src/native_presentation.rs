//! Native Kindle display polarity and portrait calibration types, backed by
//! `kindle_hw::orientation` and `kindle_hw::supervisor_protocol`.

pub use kindle_hw::orientation::{
    NativeOutputMode, NativePortraitCalibration,
    NativePortraitOrientation as NativePortraitDirection,
};

#[cfg(test)]
mod tests {
    use super::*;
    use kindle_hw::supervisor_protocol::{
        LaunchMode, NativeSnapshot, SnapshotEpdc, SnapshotPortrait,
    };
    use kindle_hw::supervisor_sock::IpcMessage;

    #[test]
    fn portrait_calibration_resolves_relative_half_turns_and_rejects_landscape() {
        for baseline in 0..4u32 {
            for (dir, flipped) in [
                (NativePortraitDirection::Up, NativePortraitDirection::Down),
                (NativePortraitDirection::Down, NativePortraitDirection::Up),
            ] {
                let cal = NativePortraitCalibration {
                    baseline_direction: Some(dir),
                    baseline_rotation: baseline,
                };
                assert_eq!(cal.resolve_direction(baseline), Some(dir));
                assert_eq!(cal.resolve_direction((baseline + 2) % 4), Some(flipped));
                assert_eq!(cal.resolve_direction((baseline + 1) % 4), None);
                assert_eq!(cal.resolve_direction((baseline + 3) % 4), None);
            }
        }
    }

    #[test]
    fn fixed_portrait_calibration_never_flips() {
        let cal = NativePortraitCalibration {
            baseline_direction: None,
            baseline_rotation: 3,
        };
        assert_eq!(cal.resolve_direction(3), None);
        assert_eq!(cal.resolve_direction(1), None);
    }

    #[test]
    fn native_and_wake_snapshots_roundtrip_kipc_v2_wire_format() {
        let hello = IpcMessage::hello_snapshot(
            1,
            SnapshotEpdc::Y8Inv,
            SnapshotPortrait::Direction(NativePortraitDirection::Down),
            3,
            LaunchMode::Normal,
            false,
        );
        let encoded_hello = hello.encode().expect("encode hello snapshot");
        let decoded_hello = IpcMessage::decode(&encoded_hello).expect("decode hello snapshot");
        assert_eq!(
            NativeSnapshot::from_ipc_message(&decoded_hello),
            Some(NativeSnapshot::new(
                SnapshotEpdc::Y8Inv,
                SnapshotPortrait::Direction(NativePortraitDirection::Down),
                3,
            ))
        );

        let wake = IpcMessage::wake_req(
            1,
            2,
            Some((SnapshotEpdc::Framebuffer, SnapshotPortrait::Calibrated, 0)),
        );
        let encoded_wake = wake.encode().expect("encode wake request");
        let decoded_wake = IpcMessage::decode(&encoded_wake).expect("decode wake request");
        assert_eq!(
            NativeSnapshot::from_ipc_message(&decoded_wake),
            Some(NativeSnapshot::new(
                SnapshotEpdc::Framebuffer,
                SnapshotPortrait::Calibrated,
                0,
            ))
        );
    }
}
