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
        NativeSnapshotRecord, SnapshotEpdc, SnapshotPortrait, WakeSnapshotRecord,
    };

    const NONCE: &str = "0123456789abcdef0123456789abcdef";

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
    fn native_and_wake_snapshots_roundtrip_canonical_wire_format() {
        let native = NativeSnapshotRecord {
            generation: 1,
            nonce: NONCE.to_owned(),
            epdc: SnapshotEpdc::Y8Inv,
            portrait: SnapshotPortrait::Direction(NativePortraitDirection::Down),
            fb_rotate: 3,
        };
        assert_eq!(NativeSnapshotRecord::parse(&native.format_line()), Some(native));

        let wake = WakeSnapshotRecord {
            generation: 1,
            nonce: NONCE.to_owned(),
            cycle: 2,
            epdc: SnapshotEpdc::Framebuffer,
            portrait: SnapshotPortrait::Calibrated,
            fb_rotate: 0,
        };
        assert_eq!(WakeSnapshotRecord::parse(&wake.format_line()), Some(wake));
    }
}
