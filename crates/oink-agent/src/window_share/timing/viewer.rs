use super::*;

// t1 and t4 are Windows QPC; t2 and t3 are Mac uptime. At t3 the Windows
// clock lies in [t4 - network, t4]. Bound asymmetry by half this interval,
// plus quantization and 500 ppm relative drift back to each individual hit.
// A later exchange can calibrate a still-live earlier hit. Never extrapolate
// an old offset forward, or use the QPC-to-QPC shortcut for a Mac input.
#[derive(Clone, Copy)]
pub(super) struct Exchange {
    pub sent: u32,
    pub received: u32,
    pub returned: u32,
    pub now: u32,
}

impl Exchange {
    pub fn calibrated(self, input: u32) -> Option<(u32, u32)> {
        let elapsed = self.now.wrapping_sub(self.sent);
        let age = self.returned.wrapping_sub(input);
        if elapsed > 50_000 || age >= LIVE {
            return None;
        }
        let network = elapsed.checked_sub(self.returned.wrapping_sub(self.received))?;
        let uncertainty = network.div_ceil(2) + 1 + (age + elapsed).div_ceil(2000);
        if uncertainty > MAX_UNCERTAINTY {
            return None;
        }
        Some((self.now.wrapping_sub(network / 2).wrapping_sub(age), uncertainty))
    }
}

#[derive(Clone, Copy)]
struct Expected {
    rtp: u32,
    start: u32,
    uncertainty: u32,
}

#[derive(Clone, Copy)]
struct Pending {
    hit: Hit,
    seen: u32,
    expected: Option<Expected>,
    matched: bool,
}

#[derive(Default)]
pub(super) struct Viewer {
    probes: VecDeque<(u32, bool)>,
    pub inputs: VecDeque<Stamp>,
    pending: VecDeque<Pending>,
    presented: VecDeque<PresentedPoint>,
}

impl Viewer {
    pub fn sent(&mut self, sent: u32, negotiated: bool) {
        if self.probes.len() == 4 {
            self.probes.pop_front();
        }
        self.probes.push_back((sent, negotiated));
    }

    pub fn refresh(&mut self, tap: &Tap, recent: &mut Recent) {
        let retained = self.inputs.len();
        self.inputs.extend(tap.drain());
        let now = display_clock_us();
        recent.advance(now);
        recent.activity(tap);
        for i in self.inputs.iter().skip(retained) {
            if now.wrapping_sub(i.at_us) < LIVE {
                recent.at(i.at_us).inputs += 1;
            }
        }
        while self.inputs.len() > STAMP_LIMIT * 3
            || self.inputs.front().is_some_and(|i| now.wrapping_sub(i.at_us) >= LIVE)
        {
            self.inputs.pop_front();
        }
        self.expire(now);
    }

    fn expire(&mut self, now: u32) {
        self.probes.retain(|(sent, _)| now.wrapping_sub(*sent) < LIVE);
        self.pending
            .retain(|p| now.wrapping_sub(p.expected.map_or(p.seen, |e| e.start)) < LIVE);
        self.presented.retain(|p| now.wrapping_sub(p.at_us) < LIVE);
    }

    pub fn frames(&mut self, clock: Exchange, negotiated: bool, hits: Vec<Hit>) -> bool {
        let Some(index) = self.probes.iter().position(|&probe| probe == (clock.sent, negotiated)) else {
            return false;
        };
        self.probes.remove(index);
        // Probe transport time is not input latency. A late response is still
        // usable for Windows-originated hits until their exact QPC times age out.
        if clock.now.wrapping_sub(clock.sent) >= LIVE {
            return false;
        }
        for hit in hits {
            if self.pending.iter().any(|p| {
                p.hit.rtp() == hit.rtp()
                    || matches!(
                        (p.hit, hit), (Hit::Viewer { sequence: a, .. }, Hit::Viewer { sequence: b, .. }) if a == b
                    )
            }) {
                continue;
            }
            let seen = match hit {
                Hit::Viewer { .. } => clock.now,
                Hit::Source { at_us, .. } => {
                    let age = clock.returned.wrapping_sub(at_us);
                    if age >= LIVE {
                        continue;
                    }
                    clock.now.wrapping_sub(age)
                }
            };
            if self.pending.len() == HISTORY {
                self.pending.pop_front();
            }
            self.pending.push_back(Pending {
                hit,
                seen,
                expected: None,
                matched: false,
            });
        }
        for p in &mut self.pending {
            if p.expected.is_none()
                && let Hit::Source { rtp, at_us } = p.hit
                && let Some((start, uncertainty)) = clock.calibrated(at_us)
            {
                p.expected = Some(Expected {
                    rtp,
                    start,
                    uncertainty,
                });
            }
        }
        true
    }

    pub fn clock_uncertain(&self, now: u32) -> bool {
        self.pending
            .iter()
            .any(|p| matches!(p.hit, Hit::Source { .. }) && p.expected.is_none() && now.wrapping_sub(p.seen) < LIVE)
    }

    pub fn points(&mut self, points: Vec<PresentedPoint>, now: u32, recent: &mut Recent) {
        recent.advance(now);
        self.expire(now);
        for point in points {
            if now.wrapping_sub(point.at_us) >= LIVE
                || self.presented.iter().any(|p| p.rtp_timestamp == point.rtp_timestamp)
            {
                continue;
            }
            // The 256 point limit is per IPC call, not the whole join window.
            if self.presented.len() == MAX_VIDEO_FPS as usize * 3 {
                self.presented.pop_front();
            }
            recent.at(point.at_us).pictures += 1;
            self.presented.push_back(point);
        }
    }

    pub fn measure(&mut self, revision: u64, now: u32, recent: &mut Recent) -> Option<(u32, TraceReport)> {
        self.expire(now);
        recent.advance(now);
        // Keep unrelated expectations and already-used identities until expiry.
        // A late batch may finish an earlier match, never replace a newer result.
        let mut batches = [Batch::default(), Batch::default()];
        for p in &mut self.pending {
            if p.matched {
                continue;
            }
            if p.expected.is_none()
                && let Hit::Viewer { rtp, sequence } = p.hit
            {
                let Ok(index) = self.inputs.binary_search_by_key(&sequence, |i| i.sequence) else {
                    // W0 also carries placements generated when a surface is
                    // installed. They say nothing about physical activity.
                    if !self.inputs.is_empty() {
                        recent.at(p.seen).unmatched = true;
                    }
                    continue;
                };
                p.expected = Some(Expected {
                    rtp,
                    start: self.inputs[index].at_us,
                    uncertainty: 0,
                });
            }
            let Some(e) = p.expected else { continue };
            if now.wrapping_sub(e.start) >= LIVE {
                continue;
            }
            let Some(point) = self.presented.iter().find(|q| q.rtp_timestamp == e.rtp) else {
                if self
                    .presented
                    .iter()
                    .any(|q| newer(q.rtp_timestamp, e.rtp) && newer(q.at_us, e.start))
                {
                    recent.at(e.start).unmatched = true;
                }
                continue;
            };
            let delay = point.at_us.wrapping_sub(e.start);
            if e.uncertainty > 0 && (delay <= e.uncertainty || e.start.wrapping_sub(point.at_us) <= e.uncertainty) {
                // The error interval crosses zero. A subsequent, tighter
                // exchange can still resolve it; this one proves no latency.
                p.expected = None;
                continue;
            }
            if delay == 0 || delay > MAX_DELAY {
                recent.at(e.start).unmatched = true;
                continue;
            }
            p.matched = true;
            recent.at(e.start).matched += 1;
            batches[usize::from(e.uncertainty != 0)].add(e, delay);
        }
        batches
            .into_iter()
            .filter_map(|b| b.finish(revision))
            .min_by_key(|(start, _)| now.wrapping_sub(*start))
    }
}

// A reader sees the latest input origin only; never blend a one-clock interval
// with a calibrated interval, even when their IPC batches finish together.
#[derive(Default)]
struct Batch {
    end: Option<Expected>,
    sum: u64,
    count: u32,
    worst: u32,
}

impl Batch {
    fn add(&mut self, e: Expected, delay: u32) {
        if self.count == MAX_HITS as u32 {
            // Start another bounded batch rather than attach a newer RTP to an
            // average containing only old observations.
            if self.end.is_some_and(|last| !newer(e.start, last.start)) {
                return;
            }
            *self = Self::default();
        }
        if self.end.is_none_or(|last| newer(e.start, last.start)) {
            self.end = Some(e);
        }
        self.sum += u64::from(delay);
        self.count += 1;
        self.worst = self.worst.max(e.uncertainty);
    }

    fn finish(self, revision: u64) -> Option<(u32, TraceReport)> {
        let end = self.end?;
        let mean = ((self.sum + u64::from(self.count / 2)) / u64::from(self.count)) as u32;
        (mean > self.worst).then_some((
            end.start,
            TraceReport {
                rtp: end.rtp,
                sample: InputLatency {
                    revision,
                    input_to_present_us: mean,
                    samples: self.count,
                    uncertainty_us: self.worst,
                    source: if self.worst == 0 {
                        WindowDirection::Viewer
                    } else {
                        WindowDirection::Source
                    },
                },
            },
        ))
    }
}
