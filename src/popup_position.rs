/// Monitor work area in physical desktop pixels, with a potentially negative origin.
#[derive(Clone, Copy)]
pub struct WorkArea {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl WorkArea {
    pub fn popup_origin(self, (x, y): (i32, i32), (width, height): (f32, f32), scale: f32) -> (i32, i32) {
        let width = (width * scale).round() as i32;
        let height = (height * scale).round() as i32;
        let gap = (12.0 * scale).round() as i32;

        // A point in the taskbar is closest to (usually outside) the adjoining work-area edge.
        let candidates = [
            (self.bottom - y, (x - width / 2, self.bottom - height - gap)),
            (y - self.top, (x - width / 2, self.top + gap)),
            (x - self.left, (self.left + gap, y - height / 2)),
            (self.right - x, (self.right - width - gap, y - height / 2)),
        ];
        let (_, (x, y)) = candidates.into_iter().min_by_key(|&(distance, _)| distance).unwrap();
        (
            clamp_axis(x, self.left, self.right, width, gap),
            clamp_axis(y, self.top, self.bottom, height, gap),
        )
    }
}

fn clamp_axis(position: i32, start: i32, end: i32, size: i32, gap: i32) -> i32 {
    let last = (end - size).max(start);
    let gap = gap.min((last - start) / 2);
    position.clamp(start + gap, last - gap)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamps_bottom_tray_on_negative_origin_at_150_percent() {
        let area = WorkArea { left: -1920, top: -200, right: 0, bottom: 840 };
        assert_eq!(area.popup_origin((-10, 860), (300.0, 200.0), 1.5), (-468, 522));
    }

    #[test]
    fn top_and_side_trays_open_inward() {
        let area = WorkArea { left: 400, top: 100, right: 1400, bottom: 800 };
        assert_eq!(area.popup_origin((950, 90), (300.0, 200.0), 1.0), (800, 112));
        assert_eq!(area.popup_origin((390, 400), (300.0, 200.0), 1.0), (412, 300));
        assert_eq!(area.popup_origin((1410, 400), (300.0, 200.0), 1.0), (1088, 300));
    }

    #[test]
    fn reduces_margins_when_the_work_area_is_tight() {
        let area = WorkArea { left: 100, top: 200, right: 405, bottom: 400 };
        assert_eq!(area.popup_origin((400, 410), (300.0, 200.0), 1.0), (103, 200));
        assert_eq!(area.popup_origin((400, 410), (500.0, 500.0), 1.0), (100, 200));
    }
}
