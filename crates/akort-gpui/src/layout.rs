//! Pure window geometry: resolves the locked logical rectangles from window size and fold state.

pub const CHROME_H: f32 = 40.0;
pub const JUMP_STRIP_H: f32 = 32.0;
pub const PANEL_TOOLBAR_H: f32 = 36.0;
pub const STATUS_H: f32 = 34.0;
pub const PORTRAIT_STATUS_H: f32 = 28.0;
pub const SPLITTER_H: f32 = 8.0;
pub const SPLITTER_GRIP: (f32, f32) = (40.0, 2.0);
pub const PORTRAIT_TOP_FRACTION: f32 = 0.45;
pub const PORTRAIT_SPLIT_MIN: f32 = 0.25;
pub const PORTRAIT_SPLIT_MAX: f32 = 0.75;
pub const PORTRAIT_COLUMN_MAX: f32 = 736.0;
pub const PORTRAIT_COMPOSER_H: f32 = 104.0;
pub const COMPOSER_H: f32 = 72.0;
pub const COMPOSER_BOTTOM_GAP: f32 = 16.0;
pub const FOLDED_RAIL_W: f32 = 60.0;
pub const FOLDED_COORDINATOR_W: f32 = 512.0;
pub const MANAGEMENT_RAIL_W: f32 = 236.0;
pub const MANAGEMENT_LIST_W: f32 = 280.0;
pub const PORTRAIT_NARROW_MAX: f32 = 900.0;
pub const LAPTOP_MIN: f32 = 1280.0;
pub const EXPANDED_MIN: f32 = 1680.0;
pub const WIDE_MIN: f32 = 2400.0;
pub const WIDE_COORDINATOR_W: f32 = 800.0;
pub const WIDE_RAIL_W: f32 = 270.0;
pub const READING_MAX: f32 = 736.0;

/// A logical-pixel rectangle; boundaries are rounded once here, never at paint.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    pub fn right(&self) -> f32 {
        self.x + self.w
    }

    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }

    /// Splits off a band of `height` from the top, returning `(band, rest)`.
    pub fn take_top(&self, height: f32) -> (Rect, Rect) {
        let total = self.h.max(0.0);
        let height = height.clamp(0.0, total);
        (
            Rect::new(self.x, self.y, self.w.max(0.0), height),
            Rect::new(self.x, self.y + height, self.w.max(0.0), total - height),
        )
    }

    /// A horizontally centered band of at most `max_w`, keeping `inset` from each side.
    pub fn centered_column(&self, max_w: f32, inset: f32) -> Rect {
        let w = (self.w - 2.0 * inset).min(max_w).max(0.0);
        Rect::new(self.x + ((self.w - w) / 2.0).round(), self.y, w, self.h)
    }

    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.x && x < self.right() && y >= self.y && y < self.bottom()
    }
}

/// Which locked width band resolved the geometry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayoutMode {
    /// Below 900px or taller than wide: panel above Coordinator, no rail.
    Portrait,
    /// 900..1679.
    Laptop,
    /// 1680..2399, rail and Coordinator interpolated.
    Expanded,
    /// 2400 and up: Coordinator capped at 800, +1px type.
    Wide,
}

/// Every rectangle a frame paints. There is no inspector column at any width.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LayoutRects {
    pub mode: LayoutMode,
    pub window: Rect,
    /// Unified 40px chrome: mission name, stage pill, Pause Tree and panel tabs.
    pub chrome: Rect,
    pub rail: Option<Rect>,
    pub folded: bool,
    /// Whole Coordinator body, including its jump strip and composer.
    pub coordinator: Rect,
    pub jump_strip: Rect,
    pub reading_column: Rect,
    pub composer: Rect,
    /// Whole Control Panel body, including its toolbar.
    pub panel: Rect,
    pub panel_toolbar: Rect,
    pub panel_body: Rect,
    pub status: Rect,
    /// Portrait only: draggable splitter and its centered grip.
    pub splitter: Option<Rect>,
    pub splitter_grip: Option<Rect>,
    /// Management replaces Coordinator + panel with a master list and detail.
    pub management_list: Option<Rect>,
    pub management_detail: Option<Rect>,
    /// Pixels added to every type size.
    pub type_bump: f32,
    pub composer_radius: f32,
}

pub type ShellLayout = LayoutRects;

impl LayoutRects {
    /// False only while a landscape window has the Control Panel collapsed.
    pub fn panel_visible(&self) -> bool {
        self.panel.w > 0.0
    }
}

pub fn clamp_portrait_fraction(fraction: f32) -> f32 {
    if fraction.is_finite() {
        fraction.clamp(PORTRAIT_SPLIT_MIN, PORTRAIT_SPLIT_MAX)
    } else {
        PORTRAIT_TOP_FRACTION
    }
}

fn portrait_vertical_bounds(height: f32) -> (f32, f32, f32, f32, f32) {
    let chrome_h = CHROME_H.min(height).max(0.0);
    let status_h = PORTRAIT_STATUS_H.min((height - chrome_h).max(0.0));
    let splitter_h = SPLITTER_H.min((height - chrome_h - status_h).max(0.0));
    let min_top_h = chrome_h;
    let max_top_h = (height - status_h - splitter_h).max(min_top_h);
    (chrome_h, status_h, splitter_h, min_top_h, max_top_h)
}

pub fn portrait_fraction_from_pointer_y(y: f32, height: f32, grab_offset: f32) -> f32 {
    if !y.is_finite() || !height.is_finite() || !grab_offset.is_finite() || height <= 0.0 {
        return PORTRAIT_TOP_FRACTION;
    }
    let h = height.round().max(1.0);
    let (_, _, _, min_top_h, max_top_h) = portrait_vertical_bounds(h);
    let clamped_top = (y - grab_offset).clamp(min_top_h, max_top_h);
    clamp_portrait_fraction(clamped_top / h)
}

pub fn mode_for(width: f32, height: f32) -> LayoutMode {
    if height > width || width < PORTRAIT_NARROW_MAX {
        LayoutMode::Portrait
    } else if width < EXPANDED_MIN {
        LayoutMode::Laptop
    } else if width < WIDE_MIN {
        LayoutMode::Expanded
    } else {
        LayoutMode::Wide
    }
}

fn expanded_columns(mode: LayoutMode, width: f32) -> (f32, f32) {
    match mode {
        LayoutMode::Laptop => (212.0, 516.0),
        LayoutMode::Expanded => {
            let t = ((width - EXPANDED_MIN) / (WIDE_MIN - EXPANDED_MIN)).clamp(0.0, 1.0);
            ((240.0 + 30.0 * t).round(), (700.0 + 80.0 * t).round())
        }
        LayoutMode::Wide | LayoutMode::Portrait => (WIDE_RAIL_W, WIDE_COORDINATOR_W),
    }
}

pub fn compute_layout(
    width: f32,
    height: f32,
    sidebar_collapsed: bool,
    management_open: bool,
) -> LayoutRects {
    compute_layout_with_split(
        width,
        height,
        sidebar_collapsed,
        management_open,
        PORTRAIT_TOP_FRACTION,
    )
}

pub fn compute_layout_with_split(
    width: f32,
    height: f32,
    sidebar_collapsed: bool,
    management_open: bool,
    portrait_fraction: f32,
) -> LayoutRects {
    compute_layout_full(
        width,
        height,
        sidebar_collapsed,
        management_open,
        false,
        portrait_fraction,
    )
}

/// Every geometry input; `panel_collapsed` gives the panel's width to the Coordinator in landscape only.
pub fn compute_layout_full(
    width: f32,
    height: f32,
    sidebar_collapsed: bool,
    management_open: bool,
    panel_collapsed: bool,
    portrait_fraction: f32,
) -> LayoutRects {
    let (width, height) = (width.round().max(0.0), height.round().max(0.0));
    let mode = mode_for(width, height);
    if mode == LayoutMode::Portrait {
        return portrait(width, height, management_open, portrait_fraction);
    }
    let window = Rect::new(0.0, 0.0, width, height);
    let chrome = Rect::new(0.0, 0.0, width, CHROME_H);
    let body_h = height - CHROME_H - STATUS_H;
    let wide = mode == LayoutMode::Wide;
    let type_bump = if wide {
        crate::theme::WIDE_TYPE_BUMP
    } else {
        0.0
    };
    let composer_inset = if wide { 48.0 } else { 18.0 };
    let reading_inset = if wide { 32.0 } else { 18.0 };

    let (expanded_rail, expanded_coordinator) = expanded_columns(mode, width);
    let folded = !management_open && sidebar_collapsed;
    let (rail_w, coordinator_w) = if management_open {
        (MANAGEMENT_RAIL_W, 0.0)
    } else if folded && mode == LayoutMode::Laptop {
        (FOLDED_RAIL_W, FOLDED_COORDINATOR_W)
    } else if folded {
        (FOLDED_RAIL_W, expanded_coordinator)
    } else {
        (expanded_rail, expanded_coordinator)
    };

    let rail = Rect::new(0.0, CHROME_H, rail_w, height - CHROME_H);
    let work_x = rail_w;
    let status = Rect::new(work_x, height - STATUS_H, width - work_x, STATUS_H);

    if management_open {
        let list = Rect::new(work_x, CHROME_H, MANAGEMENT_LIST_W, body_h);
        let detail = Rect::new(
            work_x + MANAGEMENT_LIST_W,
            CHROME_H,
            width - work_x - MANAGEMENT_LIST_W,
            body_h,
        );
        let (panel_toolbar, panel_body) = detail.take_top(PANEL_TOOLBAR_H);
        let (jump_strip, _) = list.take_top(JUMP_STRIP_H);
        return LayoutRects {
            mode,
            window,
            chrome,
            rail: Some(rail),
            folded: false,
            coordinator: list,
            jump_strip,
            reading_column: list,
            composer: Rect::new(list.x, list.bottom(), list.w, 0.0),
            panel: detail,
            panel_toolbar,
            panel_body,
            status,
            splitter: None,
            splitter_grip: None,
            management_list: Some(list),
            management_detail: Some(detail),
            type_bump,
            composer_radius: 10.0,
        };
    }

    let coordinator_w = if panel_collapsed {
        (width - work_x).max(0.0)
    } else {
        coordinator_w
    };
    let coordinator = Rect::new(work_x, CHROME_H, coordinator_w, body_h);
    let panel = Rect::new(
        work_x + coordinator_w,
        CHROME_H,
        width - work_x - coordinator_w,
        body_h,
    );
    let (jump_strip, coordinator_rest) = coordinator.take_top(JUMP_STRIP_H);
    let (panel_toolbar, panel_body) = panel.take_top(PANEL_TOOLBAR_H);
    let composer_col = if panel_collapsed {
        coordinator.centered_column(READING_MAX, reading_inset)
    } else {
        coordinator.centered_column(f32::INFINITY, composer_inset)
    };
    let composer = Rect::new(
        composer_col.x,
        coordinator.bottom() - COMPOSER_BOTTOM_GAP - COMPOSER_H,
        composer_col.w,
        COMPOSER_H,
    );
    let reading = coordinator_rest.centered_column(READING_MAX, reading_inset);
    let reading_column = Rect::new(
        reading.x,
        reading.y,
        reading.w,
        composer.y - reading.y - COMPOSER_BOTTOM_GAP,
    );

    LayoutRects {
        mode,
        window,
        chrome,
        rail: Some(rail),
        folded,
        coordinator,
        jump_strip,
        reading_column,
        composer,
        panel,
        panel_toolbar,
        panel_body,
        status,
        splitter: None,
        splitter_grip: None,
        management_list: None,
        management_detail: None,
        type_bump,
        composer_radius: 10.0,
    }
}

/// A pop-out window gives its whole client area to one panel surface; there is no rail or Coordinator.
pub fn popout_layout(width: f32, height: f32) -> LayoutRects {
    let (width, height) = (width.round(), height.round());
    let window = Rect::new(0.0, 0.0, width, height);
    let (panel_toolbar, panel_body) = window.take_top(PANEL_TOOLBAR_H);
    let empty = Rect::new(0.0, height, width, 0.0);
    LayoutRects {
        mode: mode_for(width, height),
        window,
        chrome: Rect::new(0.0, 0.0, width, 0.0),
        rail: None,
        folded: false,
        coordinator: empty,
        jump_strip: empty,
        reading_column: empty,
        composer: empty,
        panel: window,
        panel_toolbar,
        panel_body,
        status: empty,
        splitter: None,
        splitter_grip: None,
        management_list: None,
        management_detail: None,
        type_bump: if width >= WIDE_MIN {
            crate::theme::WIDE_TYPE_BUMP
        } else {
            0.0
        },
        composer_radius: 10.0,
    }
}

fn portrait(width: f32, height: f32, management_open: bool, portrait_fraction: f32) -> LayoutRects {
    let window = Rect::new(0.0, 0.0, width, height);
    let fraction = clamp_portrait_fraction(portrait_fraction);
    let (chrome_h, status_h, splitter_h, min_top_h, max_top_h) = portrait_vertical_bounds(height);
    let top_h = (fraction * height).round().clamp(min_top_h, max_top_h);
    let chrome = Rect::new(0.0, 0.0, width, chrome_h);
    let panel = Rect::new(0.0, chrome_h, width, (top_h - chrome_h).max(0.0));
    let (panel_toolbar, panel_body) = panel.take_top(PANEL_TOOLBAR_H);
    let splitter = Rect::new(0.0, top_h, width, splitter_h);
    let grip_w = SPLITTER_GRIP.0.min(width).max(0.0);
    let grip_h = SPLITTER_GRIP.1.min(splitter_h).max(0.0);
    let splitter_grip = Rect::new(
        ((width - grip_w) / 2.0).round().max(0.0),
        top_h + ((splitter_h - grip_h) / 2.0).round().max(0.0),
        grip_w,
        grip_h,
    );
    let bottom_y = top_h + splitter_h;
    let status_y = (height - status_h).max(bottom_y);
    let coordinator = Rect::new(0.0, bottom_y, width, (status_y - bottom_y).max(0.0));
    let status = Rect::new(0.0, status_y, width, (height - status_y).max(0.0));
    let (jump_strip, coordinator_rest) = coordinator.take_top(JUMP_STRIP_H);
    let column = coordinator_rest.centered_column(PORTRAIT_COLUMN_MAX, 16.0);
    let avail_h = coordinator_rest.h.max(0.0);
    let bottom_gap = COMPOSER_BOTTOM_GAP.min((avail_h - PORTRAIT_COMPOSER_H).max(0.0));
    let composer_h = PORTRAIT_COMPOSER_H.min((avail_h - bottom_gap).max(0.0));
    let composer_y = (coordinator.bottom() - bottom_gap - composer_h).max(column.y);
    let composer = Rect::new(column.x, composer_y, column.w, composer_h);
    let reading_gap = COMPOSER_BOTTOM_GAP.min((composer.y - column.y).max(0.0));
    let reading_h = (composer.y - column.y - reading_gap).max(0.0);
    let reading_column = Rect::new(column.x, column.y, column.w, reading_h);
    let management =
        management_open.then(|| Rect::new(0.0, chrome_h, width, (height - chrome_h).max(0.0)));
    LayoutRects {
        mode: LayoutMode::Portrait,
        window,
        chrome,
        rail: None,
        folded: false,
        coordinator,
        jump_strip,
        reading_column,
        composer,
        panel,
        panel_toolbar,
        panel_body,
        status,
        splitter: Some(splitter),
        splitter_grip: Some(splitter_grip),
        management_list: None,
        management_detail: management,
        type_bump: 0.0,
        composer_radius: 16.0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_nonnegative_portrait(l: &LayoutRects) {
        assert_eq!(l.mode, LayoutMode::Portrait);
        for rect in [
            l.window,
            l.chrome,
            l.panel,
            l.panel_toolbar,
            l.panel_body,
            l.splitter.expect("portrait has splitter"),
            l.splitter_grip.expect("portrait has splitter grip"),
            l.coordinator,
            l.jump_strip,
            l.reading_column,
            l.composer,
            l.status,
        ] {
            assert!(rect.w >= 0.0, "negative width in {rect:?}");
            assert!(rect.h >= 0.0, "negative height in {rect:?}");
            assert!(rect.x >= 0.0, "negative x in {rect:?}");
            assert!(rect.y >= 0.0, "negative y in {rect:?}");
            assert!(
                rect.bottom() <= l.window.h + 0.01,
                "overflow bottom {rect:?}"
            );
        }
        assert!(l.composer.y >= l.coordinator.y);
        assert!(l.composer.bottom() <= l.coordinator.bottom());
        assert!(l.reading_column.y >= l.coordinator.y);
        assert!(l.reading_column.bottom() <= l.composer.y);
    }

    #[test]
    fn body_height_is_window_minus_74() {
        let l = compute_layout(1440.0, 900.0, false, false);
        assert_eq!(l.coordinator.h, 826.0);
        let l = compute_layout(2560.0, 1440.0, false, false);
        assert_eq!(l.panel.h, 1366.0);
    }

    #[test]
    fn portrait_default_45_55_at_1080x1920() {
        let l = compute_layout(1080.0, 1920.0, false, false);
        assert_nonnegative_portrait(&l);
        assert_eq!(l.chrome, Rect::new(0.0, 0.0, 1080.0, 40.0));
        assert_eq!(l.panel, Rect::new(0.0, 40.0, 1080.0, 824.0));
        assert_eq!(l.panel.bottom(), 864.0);
        assert_eq!(l.splitter, Some(Rect::new(0.0, 864.0, 1080.0, 8.0)));
        assert_eq!(l.coordinator, Rect::new(0.0, 872.0, 1080.0, 1020.0));
        assert_eq!(l.coordinator.bottom(), 1892.0);
        assert_eq!(l.status, Rect::new(0.0, 1892.0, 1080.0, 28.0));
        assert_eq!(l.status.bottom(), 1920.0);
    }

    #[test]
    fn portrait_fraction_clamps_to_quarter_through_three_quarters() {
        let low = compute_layout_with_split(1080.0, 1920.0, false, false, 0.05);
        assert_eq!(low.splitter.unwrap().y, 480.0);

        let high = compute_layout_with_split(1080.0, 1920.0, false, false, 0.95);
        assert_eq!(high.splitter.unwrap().y, 1440.0);

        let nan = compute_layout_with_split(1080.0, 1920.0, false, false, f32::NAN);
        assert_eq!(nan.splitter.unwrap().y, 864.0);
    }

    #[test]
    fn portrait_rects_stay_nonnegative_at_minimum_320x321() {
        for fraction in [0.0, 0.25, 0.45, 0.56, 0.75, 1.0] {
            let l = compute_layout_with_split(320.0, 321.0, false, false, fraction);
            assert_nonnegative_portrait(&l);
        }
        let tiny = compute_layout_with_split(100.0, 50.0, false, true, 0.45);
        assert_nonnegative_portrait(&tiny);
    }

    #[test]
    fn pointer_y_round_trips_with_portrait_splitter_origin() {
        let grab_offset = 4.0;
        let height = 1920.0;
        for target_y in [480.0, 600.0, 864.0, 1200.0, 1440.0] {
            let fraction =
                portrait_fraction_from_pointer_y(target_y + grab_offset, height, grab_offset);
            let l = compute_layout_with_split(1080.0, height, false, false, fraction);
            assert_eq!(l.splitter.unwrap().y, target_y);
        }
        assert_eq!(
            portrait_fraction_from_pointer_y(0.0, height, grab_offset),
            PORTRAIT_SPLIT_MIN
        );
        assert_eq!(
            portrait_fraction_from_pointer_y(5000.0, height, grab_offset),
            PORTRAIT_SPLIT_MAX
        );
        assert_eq!(
            portrait_fraction_from_pointer_y(f32::NAN, height, grab_offset),
            PORTRAIT_TOP_FRACTION
        );
    }

    #[test]
    fn landscape_900_to_1279_stays_landscape_and_no_tab_auto_fold() {
        assert_eq!(mode_for(899.0, 700.0), LayoutMode::Portrait);
        assert_eq!(mode_for(900.0, 700.0), LayoutMode::Laptop);
        assert_eq!(mode_for(1080.0, 900.0), LayoutMode::Laptop);
        assert_eq!(mode_for(1279.0, 900.0), LayoutMode::Laptop);
        assert_eq!(mode_for(1080.0, 1920.0), LayoutMode::Portrait);

        let canonical = compute_layout(1440.0, 900.0, false, false);
        assert!(!canonical.folded);
        let collapsed = compute_layout(1440.0, 900.0, true, false);
        assert!(collapsed.folded);
    }
}
