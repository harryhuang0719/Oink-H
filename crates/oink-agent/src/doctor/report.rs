use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    Network,
    Capture,
    Encode,
    Send,
    Receive,
    Decode,
    Present,
    InputToPresent,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Ok,
    Warning,
    Unknown,
    Stale,
    Insufficient,
    Idle,
    Paused,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    Reconnect,
    Loss,
    Jitter,
    HighRtt,
    CaptureGaps,
    SlowCapture,
    SlowEncode,
    LowSend,
    SlowReceive,
    Queue,
    SlowDecode,
    SlowPresent,
    Dropped,
    SlowInput,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MetricKind {
    Rtt,
    Jitter,
    Loss,
    Reconnects,
    FreshFps,
    CaptureGaps,
    Callback,
    Encode,
    SentFps,
    TargetFps,
    Receive,
    Queue,
    Decode,
    Present,
    PresentedFps,
    Dropped,
    ReceiveToPresent,
    InputToPresent,
    Uncertainty,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Unit {
    Ms,
    Fps,
    Percent,
    Count,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Statistic {
    Max,
    Min,
    Total,
    Latest,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Metric {
    pub kind: MetricKind,
    pub value: f64,
    pub unit: Unit,
    pub statistic: Statistic,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Finding {
    pub stage: Stage,
    pub status: Status,
    pub reasons: Vec<Reason>,
    pub samples: u32,
    pub age_ms: Option<u64>,
    pub metrics: Vec<Metric>,
}

impl Finding {
    pub(super) fn empty(stage: Stage, status: Status) -> Self {
        Self {
            stage,
            status,
            reasons: Vec::new(),
            samples: 0,
            age_ms: None,
            metrics: Vec::new(),
        }
    }

    pub(super) fn observe(&mut self, now: Instant, at: Instant, count: u32) {
        self.samples += count;
        self.age_ms = Some(now.saturating_duration_since(at).as_millis() as u64);
    }

    pub(super) fn metric(&mut self, kind: MetricKind, statistic: Statistic, value: f64) {
        use MetricKind::*;
        let unit = match kind {
            Reconnects | Dropped => Unit::Count,
            Loss | CaptureGaps => Unit::Percent,
            FreshFps | SentFps | TargetFps | PresentedFps => Unit::Fps,
            _ => Unit::Ms,
        };
        if let Some(m) = self
            .metrics
            .iter_mut()
            .find(|m| m.kind == kind && m.statistic == statistic)
        {
            m.value = match statistic {
                Statistic::Max => m.value.max(value),
                Statistic::Min => m.value.min(value),
                Statistic::Total => m.value + value,
                Statistic::Latest => value,
            };
        } else {
            self.metrics.push(Metric {
                kind,
                value,
                unit,
                statistic,
            });
        }
    }

    pub(super) fn flag(&mut self, reason: Reason) {
        if !self.reasons.contains(&reason) {
            self.reasons.push(reason);
        }
    }

    pub(super) fn finish(&mut self, lifetime: Duration, enough: bool) {
        if self.age_ms.is_some_and(|ms| Duration::from_millis(ms) >= lifetime) {
            self.status = Status::Stale;
            self.reasons.clear();
        } else if !enough {
            if self.samples != 0 {
                self.status = Status::Insufficient;
            }
            self.reasons.clear();
        } else if self.reasons.is_empty() {
            self.status = Status::Ok;
        } else {
            self.status = Status::Warning;
        }
    }
}
