use super::*;
use std::cmp::Reverse;

#[derive(Clone, Copy)]
struct Anchor {
    rtp: u32,
    input: Stamp,
}

#[derive(Default)]
pub(super) struct Source {
    pub inputs: Vec<Stamp>,
    pub frames: Vec<CapturedPoint>,
    watermark: Option<CapturedPoint>,
    ready: VecDeque<Anchor>,
    issued: VecDeque<Anchor>,
    last_probe: Option<(u32, u32)>,
}

impl Source {
    pub fn accept_probe(&mut self, sent: u32, now: u32) -> bool {
        if let Some((previous, received)) = self.last_probe {
            let age = now.wrapping_sub(received);
            if age < 250_000 || (age < LIVE && !newer(sent, previous)) {
                return false;
            }
        }
        self.last_probe = Some((sent, now));
        true
    }

    pub fn match_frames(&mut self, revision: u64, now: u32, retained: usize, recent: &mut Recent) {
        recent.advance(now);
        self.ready.retain(|a| now.wrapping_sub(a.input.at_us) < LIVE);
        self.issued.retain(|a| now.wrapping_sub(a.input.at_us) < LIVE);
        self.watermark = self.watermark.filter(|f| now.wrapping_sub(f.captured_us) < LIVE);
        for i in &self.inputs[retained..] {
            if now.wrapping_sub(i.at_us) < LIVE {
                let counts = recent.at(i.at_us);
                if i.sequence == 0 {
                    counts.inputs += 1;
                } else {
                    counts.delivered += 1;
                }
            }
        }
        // The tap and injection worker are independent producers. A delayed
        // completion older than an already-consumed picture must not slide to
        // the next one. Equality is allowed here, but never a match below.
        self.inputs.retain(|i| {
            let age = now.wrapping_sub(i.at_us);
            age < LIVE
                && now.wrapping_sub(i.delivered_us) <= age
                && self.watermark.is_none_or(|f| !newer(f.captured_us, i.delivered_us))
        });
        self.inputs
            .sort_unstable_by_key(|i| Reverse(now.wrapping_sub(i.delivered_us)));
        let mut used = 0;
        for frame in self.frames.drain(..) {
            let age = now.wrapping_sub(frame.captured_us);
            if frame.revision != revision
                || age >= LIVE
                || self.watermark.is_some_and(|old| {
                    !newer(frame.captured_us, old.captured_us) || !newer(frame.rtp_timestamp, old.rtp_timestamp)
                })
            {
                continue;
            }
            self.watermark = Some(frame);
            let counts = recent.at(frame.captured_us);
            counts.pictures += 1;
            // One representative per distinct fresh RTP. Consume *every* prior
            // input now, even if the viewer never presents this picture. Do not
            // discard an adjacent frame just because its gap is below 25 ms.
            let mut selected: Option<Stamp> = None;
            while let Some(input) = self.inputs.get(used).copied()
                && now.wrapping_sub(input.delivered_us) > age
            {
                used += 1;
                if frame.captured_us.wrapping_sub(input.delivered_us) <= NEXT_FRAME
                    && selected.is_none_or(|old| old.sequence != 0)
                {
                    // Prefer proven local input; otherwise use the last posted
                    // W0 position, not an earlier placement in a coalesced burst.
                    selected = Some(input);
                }
            }
            if let Some(input) = selected {
                counts.anchors += 1;
                if self.ready.len() == MAX_HITS {
                    self.ready.pop_front();
                }
                self.ready.push_back(Anchor {
                    rtp: frame.rtp_timestamp,
                    input,
                });
            }
        }
        // The encoder/packetizer can publish a timely capture after our poll.
        // Apply NEXT_FRAME to its timestamp only, never to queue residence.
        self.inputs
            .drain(..used.max(self.inputs.len().saturating_sub(STAMP_LIMIT * 3)));
    }

    // Prepare without retiring anchors: W0 can reject even a small observation
    // when ordinary input is queued. Only a successful post issues the batch.
    pub fn reply(&self, sent_us: u32, received_us: u32, progress: Option<SourceProgress>) -> Option<Trace> {
        if self.ready.is_empty() && progress.is_none() {
            return None;
        }
        let hits = self
            .ready
            .iter()
            .map(|a| match a.input.sequence {
                0 => Hit::Source {
                    rtp: a.rtp,
                    at_us: a.input.at_us,
                },
                sequence => Hit::Viewer { rtp: a.rtp, sequence },
            })
            .collect();
        let returned_us = display_clock_us();
        Some(match progress {
            Some(progress) => Trace::Status {
                sent_us,
                received_us,
                returned_us,
                progress,
                hits,
            },
            None => Trace::Frames {
                sent_us,
                received_us,
                returned_us,
                hits,
            },
        })
    }

    pub fn sent(&mut self) {
        for anchor in self.ready.drain(..) {
            if self.issued.len() == HISTORY {
                self.issued.pop_front();
            }
            self.issued.push_back(anchor);
        }
    }

    pub fn reported(&mut self, rtp: u32, sample: InputLatency, now: u32) -> Option<u32> {
        let index = self.issued.iter().position(|a| a.rtp == rtp)?;
        let anchor = self.issued[index];
        if (anchor.input.sequence == 0) != (sample.source == WindowDirection::Source)
            || now.wrapping_sub(anchor.input.at_us) >= LIVE
            || self
                .issued
                .iter()
                .take(index + 1)
                .filter(|a| (a.input.sequence == 0) == (anchor.input.sequence == 0))
                .count()
                < sample.samples as usize
        {
            return None;
        }
        self.issued.remove(index);
        Some(anchor.input.at_us)
    }
}
