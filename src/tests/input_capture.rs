use enumflags2::BitFlags;
use reis::request::DeviceCapability;
use smithay::utils::Point;

use crate::input_capture::barriers::{
    barrier_hit, check_barrier, BarrierSide, PointerBarrier, Zone,
};
use crate::input_capture::capabilities::{
    filter_requested_device_capabilities, requested_session_capabilities, seat_capabilities,
    CAPABILITY_KEYBOARD, CAPABILITY_POINTER, SUPPORTED_CAPABILITIES,
};
use crate::input_capture::{
    can_activate_input_capture_state, should_disable_cancelled_input_capture, BackpressureTracker,
    EIS_BACKPRESSURE_TIMEOUT,
};

fn zone(x: i32, y: i32, width: i32, height: i32) -> Zone {
    Zone {
        x,
        y,
        width,
        height,
    }
}

fn barrier(side: BarrierSide, x1: i32, y1: i32, x2: i32, y2: i32) -> PointerBarrier {
    PointerBarrier {
        id: 1,
        side,
        x1,
        y1,
        x2,
        y2,
    }
}

#[test]
fn check_barrier_accepts_outer_monitor_edges() {
    let zones = [zone(0, 0, 100, 100)];

    assert_eq!(check_barrier(&zones, 0, 0, 0, 99), Ok(BarrierSide::Left));
    assert_eq!(
        check_barrier(&zones, 100, 0, 100, 99),
        Ok(BarrierSide::Right)
    );
    assert_eq!(check_barrier(&zones, 0, 0, 99, 0), Ok(BarrierSide::Top));
    assert_eq!(
        check_barrier(&zones, 0, 100, 99, 100),
        Ok(BarrierSide::Bottom)
    );
}

#[test]
fn check_barrier_rejects_diagonal() {
    let zones = [zone(0, 0, 100, 100)];

    assert_eq!(
        check_barrier(&zones, 10, 10, 20, 20),
        Err("Barrier coordinates not axis aligned".to_owned())
    );
}

#[test]
fn check_barrier_rejects_singularity() {
    let zones = [zone(0, 0, 100, 100)];

    assert_eq!(
        check_barrier(&zones, 0, 0, 0, 0),
        Err("Barrier cannot be a singularity".to_owned())
    );
}

#[test]
fn check_barrier_rejects_overlap_and_partial_edges() {
    let zones = [zone(0, 0, 100, 100)];

    assert_eq!(
        check_barrier(&zones, 50, 0, 50, 99),
        Err("Line overlaps with monitor region".to_owned())
    );
    assert_eq!(
        check_barrier(&zones, 0, 50, 99, 50),
        Err("Line overlaps with monitor region".to_owned())
    );
    assert_eq!(
        check_barrier(&zones, 0, -10, 0, 50),
        Err("Line partially with monitor region".to_owned())
    );
    // Portal endpoints lie inside the zone: a vertical edge ends at height - 1 and a
    // horizontal edge ends at width - 1.
    assert_eq!(
        check_barrier(&zones, 0, 0, 0, 100),
        Err("Line partially with monitor region".to_owned())
    );
    assert_eq!(
        check_barrier(&zones, 0, 0, 100, 0),
        Err("Line partially with monitor region".to_owned())
    );
}

#[test]
fn check_barrier_rejects_non_adjacent() {
    let zones = [zone(0, 0, 100, 100)];

    assert_eq!(
        check_barrier(&zones, 200, 0, 200, 99),
        Err("Barrier is not adjacent to any monitor".to_owned())
    );
    assert_eq!(
        check_barrier(&zones, 0, 200, 99, 200),
        Err("Barrier is not adjacent to any monitor".to_owned())
    );
}

#[test]
fn check_barrier_handles_adjacent_monitors() {
    let zones = [zone(0, 0, 100, 100), zone(100, 0, 100, 100)];

    // A barrier between two monitors is adjacent to both, which is rejected.
    assert_eq!(
        check_barrier(&zones, 100, 0, 100, 99),
        Err("Adjacent to multiple monitor edges".to_owned())
    );

    // Only outer edges are valid capture barriers.
    assert_eq!(check_barrier(&zones, 0, 0, 0, 99), Ok(BarrierSide::Left));
    assert_eq!(
        check_barrier(&zones, 200, 0, 200, 99),
        Ok(BarrierSide::Right)
    );
}

#[test]
fn barrier_hit_left_edge_and_y_range() {
    let left = barrier(BarrierSide::Left, 0, 10, 0, 30);

    assert!(barrier_hit(
        &left,
        Point::from((1.0, 20.0)),
        Point::from((-0.5, 20.0))
    ));
    assert!(barrier_hit(
        &left,
        Point::from((0.0, 10.0)),
        Point::from((-1.0, 10.0))
    ));
    assert!(barrier_hit(
        &left,
        Point::from((0.0, 30.0)),
        Point::from((-1.0, 30.0))
    ));
    assert!(!barrier_hit(
        &left,
        Point::from((1.0, 9.9)),
        Point::from((-1.0, 9.9))
    ));
    assert!(!barrier_hit(
        &left,
        Point::from((1.0, 30.1)),
        Point::from((-1.0, 30.1))
    ));
    assert!(!barrier_hit(
        &left,
        Point::from((-1.0, 20.0)),
        Point::from((-2.0, 20.0))
    ));
}

#[test]
fn barrier_hit_checks_interpolated_crossing_point() {
    let left = barrier(BarrierSide::Left, 0, 10, 0, 30);

    // Diagonal motion crosses the edge between the two samples, at y = 15.
    assert!(barrier_hit(
        &left,
        Point::from((1.0, 5.0)),
        Point::from((-1.0, 25.0))
    ));
    // The same diagonal crosses at y = 5, outside the barrier's y range.
    assert!(!barrier_hit(
        &left,
        Point::from((1.0, -5.0)),
        Point::from((-1.0, 15.0))
    ));
}

#[test]
fn barrier_hit_right_edge_catches_fractional_crossing() {
    let right = barrier(BarrierSide::Right, 100, 0, 100, 100);

    assert!(barrier_hit(
        &right,
        Point::from((99.0, 50.0)),
        Point::from((100.0, 50.0))
    ));
    assert!(barrier_hit(
        &right,
        Point::from((99.5, 50.0)),
        Point::from((100.0, 50.0))
    ));
    assert!(!barrier_hit(
        &right,
        Point::from((100.0, 50.0)),
        Point::from((101.0, 50.0))
    ));
    assert!(!barrier_hit(
        &right,
        Point::from((99.0, 100.1)),
        Point::from((101.0, 100.1))
    ));
}

#[test]
fn barrier_hit_top_and_bottom_edges() {
    let top = barrier(BarrierSide::Top, 10, 0, 30, 0);
    let bottom = barrier(BarrierSide::Bottom, 10, 100, 30, 100);

    assert!(barrier_hit(
        &top,
        Point::from((20.0, 1.0)),
        Point::from((20.0, -0.5))
    ));
    assert!(barrier_hit(
        &top,
        Point::from((10.0, 0.0)),
        Point::from((10.0, -1.0))
    ));
    assert!(barrier_hit(
        &top,
        Point::from((30.0, 0.0)),
        Point::from((30.0, -1.0))
    ));
    assert!(!barrier_hit(
        &top,
        Point::from((9.9, 1.0)),
        Point::from((9.9, -1.0))
    ));
    assert!(!barrier_hit(
        &top,
        Point::from((30.1, 1.0)),
        Point::from((30.1, -1.0))
    ));

    assert!(barrier_hit(
        &bottom,
        Point::from((20.0, 99.0)),
        Point::from((20.0, 100.0))
    ));
    assert!(barrier_hit(
        &bottom,
        Point::from((20.0, 98.0)),
        Point::from((20.0, 100.0))
    ));
    assert!(barrier_hit(
        &bottom,
        Point::from((20.0, 99.5)),
        Point::from((20.0, 100.0))
    ));
    assert!(!barrier_hit(
        &bottom,
        Point::from((20.0, 100.0)),
        Point::from((20.0, 101.0))
    ));
}

#[test]
fn supported_capabilities_are_keyboard_and_pointer() {
    assert_eq!(CAPABILITY_KEYBOARD, 1);
    assert_eq!(CAPABILITY_POINTER, 2);
    assert_eq!(SUPPORTED_CAPABILITIES, 3);
    assert_eq!(
        SUPPORTED_CAPABILITIES,
        CAPABILITY_KEYBOARD | CAPABILITY_POINTER
    );
}

#[test]
fn requested_session_capabilities_intersect_supported() {
    assert_eq!(requested_session_capabilities(0), 0);
    assert_eq!(
        requested_session_capabilities(CAPABILITY_KEYBOARD),
        CAPABILITY_KEYBOARD
    );
    assert_eq!(
        requested_session_capabilities(CAPABILITY_POINTER),
        CAPABILITY_POINTER
    );
    assert_eq!(
        requested_session_capabilities(CAPABILITY_KEYBOARD | CAPABILITY_POINTER),
        SUPPORTED_CAPABILITIES
    );
    // 4 is touch, which niri does not implement.
    assert_eq!(requested_session_capabilities(4), 0);
    assert_eq!(requested_session_capabilities(7), SUPPORTED_CAPABILITIES);
    assert_eq!(
        requested_session_capabilities(u32::MAX),
        SUPPORTED_CAPABILITIES
    );
}

#[test]
fn seat_capabilities_match_session_mask() {
    assert_eq!(seat_capabilities(0), BitFlags::empty());
    assert_eq!(
        seat_capabilities(CAPABILITY_KEYBOARD),
        BitFlags::from(DeviceCapability::Keyboard)
    );

    let pointer = seat_capabilities(CAPABILITY_POINTER);
    assert!(pointer.contains(DeviceCapability::Pointer));
    assert!(pointer.contains(DeviceCapability::Button));
    assert!(pointer.contains(DeviceCapability::Scroll));
    assert!(!pointer.contains(DeviceCapability::Keyboard));

    let both = seat_capabilities(SUPPORTED_CAPABILITIES);
    assert!(both.contains(DeviceCapability::Keyboard));
    assert!(both.contains(DeviceCapability::Pointer));
    assert!(both.contains(DeviceCapability::Button));
    assert!(both.contains(DeviceCapability::Scroll));
}

#[test]
fn keyboard_only_session_drops_pointer_requests() {
    assert_eq!(
        filter_requested_device_capabilities(true, true, CAPABILITY_KEYBOARD),
        (false, true)
    );
    assert_eq!(
        filter_requested_device_capabilities(true, false, CAPABILITY_KEYBOARD),
        (false, false)
    );
}

#[test]
fn pointer_only_session_drops_keyboard_requests() {
    assert_eq!(
        filter_requested_device_capabilities(true, true, CAPABILITY_POINTER),
        (true, false)
    );
    assert_eq!(
        filter_requested_device_capabilities(false, true, CAPABILITY_POINTER),
        (false, false)
    );
}

#[test]
fn empty_session_capabilities_drop_all_requests() {
    assert_eq!(
        filter_requested_device_capabilities(true, true, 0),
        (false, false)
    );
}

#[test]
fn activation_is_allowed_only_without_blockers() {
    for blockers in 0u8..64 {
        let locked = blockers & 1 != 0;
        let active_session = blockers & 2 != 0;
        let pressed_key = blockers & 4 != 0;
        let pressed_button = blockers & 8 != 0;
        let pointer_grabbed = blockers & 16 != 0;
        let keyboard_grabbed = blockers & 32 != 0;
        assert_eq!(
            can_activate_input_capture_state(
                locked,
                active_session,
                pressed_key,
                pressed_button,
                pointer_grabbed,
                keyboard_grabbed,
            ),
            blockers == 0
        );
    }
}

#[test]
fn cancelled_capture_disables_only_after_input_release() {
    assert!(!should_disable_cancelled_input_capture(false, true, true));
    assert!(!should_disable_cancelled_input_capture(true, false, true));
    assert!(!should_disable_cancelled_input_capture(true, true, false));
    assert!(should_disable_cancelled_input_capture(true, true, true));
}

#[test]
fn backpressure_times_out_after_continuous_stall() {
    let start = std::time::Instant::now();
    let mut tracker = BackpressureTracker::default();

    assert!(!tracker.note_would_block(start));
    assert!(!tracker.note_would_block(start + std::time::Duration::from_secs(4)));
    assert!(tracker.note_would_block(start + EIS_BACKPRESSURE_TIMEOUT));

    tracker.reset();
    assert!(!tracker.note_would_block(start + EIS_BACKPRESSURE_TIMEOUT * 2));
}
