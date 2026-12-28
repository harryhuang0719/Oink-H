//! Exit identity, normal pressure and landing have one lifetime across native
//! detection, hosted drags, and delayed hold/export acknowledgements.
use super::*;
use crate::router::ExitEdge;

#[derive(Clone, Debug)]
pub(in crate::router) struct EdgeGesture {
    pub edge: ExitEdge,
    pub landing: ScreenPos,
    pub at: Point,
    probe_at: Option<Point>,
    pressure: DampingDepth,
    pub crossing: Option<std::time::Instant>,
}
impl EdgeGesture {
    #[cfg(test)]
    pub fn fixture(source: DeviceId, target: DeviceId, at: Point, normal: (f64, f64), pressure: f64) -> Self {
        let mut gesture = Self::new(
            ExitEdge::fixture(crate::ScreenId::new(source, "screen"), normal),
            ScreenPos::new(crate::ScreenId::new(target, "screen"), at),
            at,
        );
        gesture.push(pressure, 1.);
        gesture.probe_at = Some(at);
        gesture
    }

    pub fn new(edge: ExitEdge, landing: ScreenPos, at: Point) -> Self {
        Self {
            edge,
            landing,
            at,
            probe_at: None,
            pressure: DampingDepth::default(),
            crossing: None,
        }
    }
    pub fn same_edge(&self, edge: &ExitEdge, landing: &ScreenPos) -> bool {
        self.edge == *edge && self.landing.screen == landing.screen
    }
    pub fn select(&mut self, edge: ExitEdge, landing: ScreenPos, at: Point) {
        if !self.same_edge(&edge, &landing) {
            self.pressure = DampingDepth::default();
            self.crossing = None;
        }
        self.edge = edge;
        self.landing = landing;
        self.at = at;
    }
    pub fn push(&mut self, amount: f64, threshold: f64) {
        self.pressure.push(amount);
        if self.crossed(threshold) {
            self.crossing.get_or_insert_with(std::time::Instant::now);
        }
    }
    pub fn crossed(&self, threshold: f64) -> bool {
        self.pressure.crossed(threshold)
    }
    pub fn follow(&mut self, at: Point, landing: ScreenPos) {
        self.at = at;
        // Tangent movement never adds pressure or replays normal travel already
        // paid when the gesture selected this portal.
        if self.edge.normal.0 == 0. {
            self.landing.local.x = landing.local.x;
        } else {
            self.landing.local.y = landing.local.y;
        }
    }
    pub fn probing(&self) -> bool {
        self.probe_at.is_some()
    }
    /// Leave ordinary selections alone on first touch. Arm the native catcher
    /// a quarter of the way through a push so discovery still runs ahead of
    /// handoff. A single decisive motion can do both without another event.
    pub fn follow_probe(&mut self, threshold: f64) -> bool {
        let needed = match self.probe_at {
            None => self.crossed(threshold * 0.25),
            Some(p) => (p.x - self.at.x).abs() > PROBE_FOLLOW_UNITS || (p.y - self.at.y).abs() > PROBE_FOLLOW_UNITS,
        };
        if needed {
            self.probe_at = Some(self.at);
        }
        needed
    }
}
