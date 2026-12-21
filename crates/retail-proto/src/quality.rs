//! Link quality from a peer's round trips (`PeerStatus.rtt_history`: one
//! ping every 2 s while traffic flows, `u16::MAX` for no answer): loss,
//! jitter and a grade for real-time use such as game streaming and calls.
//!
//! Computed where it is shown (CLI, tray), so it works with any daemon that
//! reports the history.

/// `PeerStatus.rtt_history` marks a ping with no answer with this
pub const NO_ANSWER: u16 = u16::MAX;
/// One sample every 2 s: the last minute
pub const RECENT: usize = 30;
/// Fewer samples say too little
pub const MIN_SAMPLES: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Quality {
    /// Pings counted
    pub samples: usize,
    /// Percent of them that got no answer
    pub loss_pct: f32,
    /// Mean of the answered round trips
    pub rtt_ms: Option<u32>,
    /// Mean change between consecutive answered round trips
    pub jitter_ms: Option<u32>,
    pub grade: Grade,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Grade {
    /// Fine for streaming and games
    Good,
    /// Noticeable: stutter or input lag now and then
    Fair,
    /// Streams will stutter or drop
    Poor,
}

impl Grade {
    pub fn word(self) -> &'static str {
        match self {
            Grade::Good => "good",
            Grade::Fair => "fair",
            Grade::Poor => "poor",
        }
    }
}

/// The quality over the newest `window` samples, `None` with fewer than
/// [`MIN_SAMPLES`] (an idle peer is not pinged)
pub fn of(history: &[u16], window: usize) -> Option<Quality> {
    let recent = &history[history.len().saturating_sub(window)..];
    if recent.len() < MIN_SAMPLES {
        return None;
    }
    let answered: Vec<u32> = recent
        .iter()
        .filter(|&&r| r != NO_ANSWER)
        .map(|&r| u32::from(r))
        .collect();
    let lost = recent.len() - answered.len();
    let loss_pct = lost as f32 * 100.0 / recent.len() as f32;
    let rtt_ms =
        (!answered.is_empty()).then(|| answered.iter().sum::<u32>() / answered.len() as u32);
    let jitter_ms = (answered.len() >= 2).then(|| {
        let diffs: u32 = answered.windows(2).map(|w| w[0].abs_diff(w[1])).sum();
        diffs / (answered.len() as u32 - 1)
    });
    let grade = grade(loss_pct, rtt_ms, jitter_ms);
    Some(Quality {
        samples: recent.len(),
        loss_pct,
        rtt_ms,
        jitter_ms,
        grade,
    })
}

/// Thresholds for interactive streams: Moonlight and similar feel lag past
/// about 50 ms and stutter with a few percent of loss or jumpy delays
fn grade(loss_pct: f32, rtt: Option<u32>, jitter: Option<u32>) -> Grade {
    let Some(rtt) = rtt else {
        return Grade::Poor;
    };
    let jitter = jitter.unwrap_or(0);
    if loss_pct >= 5.0 || rtt >= 100 || jitter >= 30 {
        Grade::Poor
    } else if loss_pct >= 1.0 || rtt >= 50 || jitter >= 10 {
        Grade::Fair
    } else {
        Grade::Good
    }
}

impl Quality {
    /// `12 ms, jitter 3 ms, loss 0%`
    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        if let Some(r) = self.rtt_ms {
            parts.push(format!("{r} ms"));
        }
        if let Some(j) = self.jitter_ms {
            parts.push(format!("jitter {j} ms"));
        }
        let loss = if self.loss_pct > 0.0 && self.loss_pct < 1.0 {
            format!("{:.1}", self.loss_pct)
        } else {
            format!("{:.0}", self.loss_pct)
        };
        parts.push(format!("loss {loss}%"));
        parts.join(", ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn too_few_samples_say_nothing() {
        assert_eq!(of(&[], RECENT), None);
        assert_eq!(of(&[10, 10, 10, 10], RECENT), None);
    }

    #[test]
    fn a_steady_link_is_good() {
        let q = of(&[10, 11, 10, 12, 10, 11], RECENT).unwrap();
        assert_eq!(q.samples, 6);
        assert_eq!(q.loss_pct, 0.0);
        assert_eq!(q.rtt_ms, Some(10));
        assert_eq!(q.jitter_ms, Some(1));
        assert_eq!(q.grade, Grade::Good);
        assert_eq!(q.summary(), "10 ms, jitter 1 ms, loss 0%");
    }

    #[test]
    fn lost_pings_count_as_loss_and_are_left_out_of_jitter() {
        let mut h = vec![20u16; 18];
        h.push(NO_ANSWER);
        h.push(NO_ANSWER);
        let q = of(&h, RECENT).unwrap();
        assert_eq!(q.loss_pct, 10.0);
        assert_eq!(q.rtt_ms, Some(20));
        assert_eq!(q.jitter_ms, Some(0));
        assert_eq!(q.grade, Grade::Poor);
    }

    #[test]
    fn jumpy_or_slow_links_grade_lower() {
        // 15 ms of jitter: fair
        let q = of(&[10, 25, 10, 25, 10, 25], RECENT).unwrap();
        assert_eq!(q.jitter_ms, Some(15));
        assert_eq!(q.grade, Grade::Fair);
        // 60 ms: fair; 120 ms: poor
        assert_eq!(of(&[60; 6], RECENT).unwrap().grade, Grade::Fair);
        assert_eq!(of(&[120; 6], RECENT).unwrap().grade, Grade::Poor);
        // nothing answered at all
        let q = of(&[NO_ANSWER; 6], RECENT).unwrap();
        assert_eq!((q.rtt_ms, q.jitter_ms, q.loss_pct), (None, None, 100.0));
        assert_eq!(q.grade, Grade::Poor);
    }

    #[test]
    fn only_the_window_counts() {
        // an old bad patch has scrolled out of the last minute
        let mut h = vec![NO_ANSWER; 100];
        h.extend([10u16; RECENT]);
        assert_eq!(of(&h, RECENT).unwrap().grade, Grade::Good);
        assert!(of(&h, h.len()).unwrap().loss_pct > 50.0);
    }

    #[test]
    fn small_loss_keeps_a_decimal() {
        let mut h = vec![10u16; 299];
        h.push(NO_ANSWER);
        assert_eq!(
            of(&h, 300).unwrap().summary(),
            "10 ms, jitter 0 ms, loss 0.3%"
        );
    }
}
