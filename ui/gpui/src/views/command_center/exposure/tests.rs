use super::*;

fn rect(left: f32, top: f32, width: f32, height: f32) -> Bounds<Pixels> {
    Bounds::new(point(px(left), px(top)), size(px(width), px(height)))
}

fn sample_snapshot(generation: u64, scroll: Option<ScrollHandle>) -> PaintedSnapshot {
    let mut visible_requests = BTreeSet::new();
    visible_requests.insert("req-1".to_owned());
    let mut visible_events = BTreeSet::new();
    visible_events.insert(EventKey::Host("ev-1".to_owned()));
    visible_events.insert(EventKey::Device(2));
    let (scroll_offset, viewport) = match scroll.as_ref() {
        Some(handle) => (handle.offset(), handle.bounds()),
        None => (point(px(0.0), px(0.0)), rect(0.0, 100.0, 320.0, 300.0)),
    };
    PaintedSnapshot {
        generation,
        scroll,
        scroll_offset,
        viewport,
        visible_range: Some(VisibleRange {
            top: 100.0,
            bottom: 400.0,
        }),
        first_event_top: Some(100.0),
        visible_requests,
        visible_events,
    }
}

#[test]
fn overlap_requires_half_of_full_row_area_and_respects_mask() {
    let viewport = rect(0.0, 100.0, 300.0, 200.0);
    let full_mask = rect(0.0, 0.0, 600.0, 600.0);

    assert!(is_half_visible(
        viewport,
        full_mask,
        rect(0.0, 100.0, 300.0, 44.0)
    ));
    assert!(is_half_visible(
        viewport,
        full_mask,
        rect(0.0, 78.0, 300.0, 44.0)
    ));
    assert!(!is_half_visible(
        viewport,
        full_mask,
        rect(0.0, 77.0, 300.0, 44.0)
    ));
    assert!(is_half_visible(
        viewport,
        full_mask,
        rect(0.0, 278.0, 300.0, 44.0)
    ));
    assert!(!is_half_visible(
        viewport,
        full_mask,
        rect(0.0, 279.0, 300.0, 44.0)
    ));

    // An 8 px slice in an 8 px viewport must not pass for a 44 px row.
    let tiny_viewport = rect(0.0, 100.0, 300.0, 8.0);
    assert!(!is_half_visible(
        tiny_viewport,
        full_mask,
        rect(0.0, 100.0, 300.0, 44.0)
    ));

    // Horizontal mask clipping uses full row area.
    let half_wide_mask = rect(0.0, 0.0, 150.0, 600.0);
    let narrow_mask = rect(0.0, 0.0, 149.0, 600.0);
    assert!(is_half_visible(
        viewport,
        half_wide_mask,
        rect(0.0, 100.0, 300.0, 44.0)
    ));
    assert!(!is_half_visible(
        viewport,
        narrow_mask,
        rect(0.0, 100.0, 300.0, 44.0)
    ));

    // Vertical mask clipping inside a larger viewport.
    let clip_mask = rect(0.0, 100.0, 300.0, 20.0);
    assert!(!is_half_visible(
        viewport,
        clip_mask,
        rect(0.0, 100.0, 300.0, 44.0)
    ));
}

#[test]
fn row_slot_visible_uses_full_row_height_threshold() {
    let range = VisibleRange {
        top: 100.0,
        bottom: 300.0,
    };
    assert!(row_slot_visible(100.0, 0, 48.0, 44.0, &range));
    assert!(row_slot_visible(100.0, 3, 48.0, 44.0, &range));
    assert!(!row_slot_visible(100.0, 5, 48.0, 44.0, &range));
    assert!(!row_slot_visible(10.0, 0, 48.0, 44.0, &range));

    let tiny_range = VisibleRange {
        top: 100.0,
        bottom: 108.0,
    };
    assert!(!row_slot_visible(100.0, 0, 44.0, 44.0, &tiny_range));
}

#[test]
fn row_zero_top_derives_from_scrolled_uniform_list_index() {
    // Row 10 painted at y = 540 with 44 px stride implies row 0 sits at y = 100.
    assert_eq!(row_zero_top(540.0, 10, 44.0), 100.0);
    // Row 10 scrolled into the top of the viewport at y = 100 implies row 0 is at y = -340.
    assert_eq!(row_zero_top(100.0, 10, 44.0), -340.0);
}

#[test]
fn late_report_after_clear_is_dropped() {
    let tracker = ExposureTracker::new();
    let stale_gen = tracker.state.borrow().generation;
    let snapshot = sample_snapshot(stale_gen, None);

    tracker.clear();

    assert_eq!(commit_snapshot(&tracker.state, snapshot, true, false), None);
    assert_eq!(tracker.update_visibility(true, false), None);
}

#[test]
fn cover_and_uncover_reevaluate_without_repaint_and_drop_stale_geometry() {
    let tracker = ExposureTracker::new();
    let scroll = ScrollHandle::new();
    let generation = tracker.state.borrow().generation;
    let snapshot = sample_snapshot(generation, Some(scroll.clone()));

    let initial = commit_snapshot(&tracker.state, snapshot, true, false)
        .expect("initial painted frame emits");
    assert_eq!(initial.exposed.requests.len(), 1);
    assert_eq!(initial.exposed.events.len(), 2);

    // Unchanged visibility does not emit again.
    assert_eq!(tracker.update_visibility(true, false), None);

    // Covering reports empty exposed rows without a repaint.
    let covered = tracker
        .update_visibility(true, true)
        .expect("covering emits empty report");
    assert!(covered.covered);
    assert!(covered.exposed.requests.is_empty());
    assert!(covered.exposed.events.is_empty());

    // Uncovering reports the visible rows again without a repaint.
    let uncovered = tracker
        .update_visibility(true, false)
        .expect("uncovering restores visible rows");
    assert!(!uncovered.covered);
    assert_eq!(uncovered.exposed.requests.len(), 1);
    assert_eq!(uncovered.exposed.events.len(), 2);

    // Window going inactive reports empty exposed rows.
    let inactive = tracker
        .update_visibility(false, false)
        .expect("inactive window clears exposed rows");
    assert!(!inactive.window_active);
    assert!(inactive.exposed.events.is_empty());

    // Scrolling invalidates cached geometry so stale coordinates are never reused.
    scroll.set_offset(point(px(0.0), px(-88.0)));
    assert_eq!(tracker.update_visibility(true, false), None);
}

#[test]
fn invalidate_geometry_prevents_reusing_old_list_snapshot() {
    let tracker = ExposureTracker::new();
    let generation = tracker.state.borrow().generation;
    let snapshot = sample_snapshot(generation, None);
    assert!(commit_snapshot(&tracker.state, snapshot, true, true).is_some());

    tracker.invalidate_geometry();
    assert_eq!(tracker.update_visibility(true, false), None);
}
