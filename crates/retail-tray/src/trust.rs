//! What the network's server changed (see the daemon's trust.rs): each question
//! is put to the user in a notice, once.

use std::collections::BTreeMap;

use retail_client::trust::{Question, questions};
use retail_proto::api::TrustStatus;

use crate::notice::Body;
use crate::ssh::Event;

#[derive(Default)]
pub struct Watch {
    /// Also those whose notice the user has closed
    asked: BTreeMap<String, Question>,
}

impl Watch {
    pub fn update(&mut self, t: Option<&TrustStatus>) -> Vec<Event> {
        let now: BTreeMap<_, _> = t.map(questions).unwrap_or_default().into_iter().collect();
        let gone = self.asked.keys().filter(|k| !now.contains_key(*k));
        let mut events: Vec<Event> = gone.map(|k| Event::Close(k.clone())).collect();
        for (key, q) in &now {
            if self.asked.get(key) != Some(q) {
                events.push(Event::Show(key.clone(), Body::Trust(q.clone())));
            }
        }
        self.asked = now;
        events
    }

    /// The answer did not arrive
    pub fn ask_again(&mut self, key: &str) {
        self.asked.remove(key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use retail_proto::Key;
    use retail_proto::api::{TrustAsk, TrustRequest};

    #[test]
    fn each_question_is_put_once() {
        let mut t = TrustStatus::default();
        t.requests.push(TrustRequest {
            node_key: Key([1; 32]),
            name: "laptop".into(),
            ask: TrustAsk::Device,
        });
        let mut w = Watch::default();
        assert_eq!(w.update(Some(&t)).len(), 1);
        assert_eq!(w.update(Some(&t)).len(), 0);
        t.requests.clear();
        assert!(matches!(w.update(Some(&t))[..], [Event::Close(_)]));
    }
}
