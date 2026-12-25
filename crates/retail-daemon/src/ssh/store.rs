//! Who may open a terminal here, kept per network. This device's own key
//! there names it, so a new registration starts with everything off.

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::{Context, Result};
use retail_proto::Key;
use retail_proto::api::SshKnown;
use serde::{Deserialize, Serialize};

use crate::engine::SshPeer;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Net {
    #[serde(default)]
    pub on: bool,
    /// Where terminals open: the account of whoever turned it on
    #[serde(default)]
    pub account: Option<Account>,
    #[serde(default)]
    pub always_own: bool,
    #[serde(default)]
    pub devices: Vec<Known>,
    /// Devices this one opened terminals on, by name
    #[serde(default)]
    pub opened: BTreeMap<String, Key>,
    /// The same by what they call themselves, as the apps show them. Several
    /// may have one name.
    #[serde(default)]
    pub shown: BTreeMap<String, Vec<Key>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Account {
    pub name: String,
    /// Not on Windows
    pub uid: u32,
    /// What Windows knows it by
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sid: Option<String>,
}

impl Account {
    /// The name to log in with. One that is not plain, as Windows allows,
    /// stays here: the server knows only one account, whatever it is called.
    pub fn login(&self) -> &str {
        match super::wire::plain_account(&self.name) {
            true => &self.name,
            false => "user",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Known {
    pub key: Key,
    pub name: String,
    /// What it was called when the user decided about it, if it has another
    /// name now
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decided_as: Option<String>,
    pub state: SshKnown,
    /// The user has let this key in, having compared the code that both
    /// devices showed. Until then its name is only what the server says.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub confirmed: bool,
    #[serde(default)]
    pub last_used: Option<i64>,
}

impl Known {
    /// Whether it has this name, or had it when the user decided about it
    pub fn called(&self, name: &str) -> bool {
        self.name.eq_ignore_ascii_case(name) || self.was_called(name)
    }

    pub fn was_called(&self, name: &str) -> bool {
        (self.decided_as.as_ref()).is_some_and(|n| n.eq_ignore_ascii_case(name))
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Verdict {
    Open,
    Ask,
    Refuse,
}

impl Net {
    pub fn known(&self, key: &Key) -> Option<&Known> {
        self.devices.iter().find(|d| d.key == *key)
    }

    pub fn blocks(&self, key: &Key) -> bool {
        self.known(key)
            .is_some_and(|d| d.state == SshKnown::Blocked)
    }

    /// What to do with a device that wants a terminal. A block wins over
    /// everything, and without the groups' permission there is not even a
    /// question.
    pub fn verdict(&self, peer: &SshPeer) -> Verdict {
        let known = self.known(&peer.key).map(|d| d.state);
        if !self.on || !peer.may_ask || known == Some(SshKnown::Blocked) {
            return Verdict::Refuse;
        }
        // Whose a device is, only the server says. So that alone lets nobody
        // in: the user has said so once, for this key.
        let own = self.always_own && peer.own;
        match known {
            Some(SshKnown::Allowed) => Verdict::Open,
            Some(SshKnown::Own) if own => Verdict::Open,
            _ => Verdict::Ask,
        }
    }

    fn set(&mut self, key: Key, name: &str, state: SshKnown) {
        let before = self.known(&key).cloned();
        // Taken back, it stays the one that had the name before: that is what
        // a later "allow" by it may mean
        let decided_as = (before.as_ref())
            .filter(|_| state != SshKnown::Allowed)
            .map(|d| d.decided_as.as_ref().unwrap_or(&d.name).clone())
            .filter(|n| n != name);
        self.devices.retain(|d| d.key != key);
        self.devices.push(Known {
            key,
            name: name.to_string(),
            decided_as,
            state,
            confirmed: before.as_ref().is_some_and(|d| d.confirmed)
                || matches!(state, SshKnown::Allowed | SshKnown::Own),
            last_used: before.and_then(|d| d.last_used),
        });
    }

    /// The user was told if another device had this name, so that one is no
    /// longer let in
    pub fn allow(&mut self, key: Key, name: &str) {
        self.devices
            .retain(|d| d.name != name || matches!(d.state, SshKnown::Blocked | SshKnown::Ask));
        self.set(key, name, SshKnown::Allowed);
    }

    /// Whether letting this one in once is enough
    pub fn once_for_all(&self, peer: &SshPeer) -> bool {
        self.always_own && peer.own
    }

    /// The user has let it in, and does so with all of their own devices
    pub fn allow_own(&mut self, key: Key, name: &str) {
        self.set(key, name, SshKnown::Own);
    }

    pub fn block(&mut self, key: Key, name: &str) {
        self.set(key, name, SshKnown::Blocked);
    }

    /// The next time it is asked about, as if it had never been here
    pub fn forget(&mut self, key: &Key) {
        self.devices.retain(|d| d.key != *key);
    }

    pub fn confirmed(&self, key: &Key) -> bool {
        self.known(key).is_some_and(|d| d.confirmed)
    }

    /// Let in for once: it is asked about again, but without a code
    pub fn confirm(&mut self, key: Key, name: &str) {
        if self.known(&key).is_none() {
            self.set(key, name, SshKnown::Ask);
        }
        if let Some(d) = self.devices.iter_mut().find(|d| d.key == key) {
            d.confirmed = true;
        }
    }

    pub fn always_own(&mut self, on: bool) {
        self.always_own = on;
        if !on {
            for d in &mut self.devices {
                if d.state == SshKnown::Own {
                    d.state = SshKnown::Ask;
                }
            }
        }
    }

    /// It opens a terminal now
    pub fn used(&mut self, peer: &SshPeer, at: i64) {
        if let Some(d) = self.devices.iter_mut().find(|d| d.key == peer.key) {
            d.last_used = Some(at);
            if d.name != peer.name {
                let before = std::mem::replace(&mut d.name, peer.name.clone());
                d.decided_as.get_or_insert(before);
            }
            d.decided_as.take_if(|n| *n == peer.name);
        }
    }

    /// Whether it lets in anything that `before` did not
    pub fn gives_more_than(&self, before: &Net) -> bool {
        // How far each lets a device in, if it is an own one
        let far = |n: &Net, key: &Key| match n.known(key).map(|d| d.state) {
            Some(SshKnown::Blocked) => 0,
            Some(SshKnown::Allowed) => 3,
            Some(SshKnown::Own) if n.always_own => 2,
            _ => 1,
        };
        let devices = self.devices.iter().chain(&before.devices);
        (self.on && !before.on)
            || (self.always_own && !before.always_own)
            || (self.on && self.account != before.account)
            || (devices.map(|d| &d.key)).any(|k| far(self, k) > far(before, k))
    }

    /// Another device had this name when it was allowed or blocked
    pub fn renamed(&self, peer: &SshPeer) -> bool {
        self.another(&peer.key, &peer.name)
    }

    /// Whether another device than `key` is remembered under `name`
    pub fn another(&self, key: &Key, name: &str) -> bool {
        (self.devices.iter()).any(|d| d.key != *key && d.called(name))
    }

    /// Whether the device last opened under one of these names was another:
    /// that name. `shown`: what it calls itself, if it was chosen by that.
    pub fn other_before(&self, key: &Key, names: &[String], shown: Option<&str>) -> Option<String> {
        let other = |n: &&String| self.opened.get(*n).is_some_and(|k| k != key);
        let shown = shown.filter(|n| {
            (self.shown.get(&n.to_lowercase())).is_some_and(|keys| !keys.contains(key))
        });
        (names.iter().rev().find(other).cloned()).or(shown.map(str::to_string))
    }

    pub fn note_opened(&mut self, key: Key, names: &[String], shown: &str) {
        (self.opened).extend(names.iter().map(|n| (n.clone(), key)));
        let keys = self.shown.entry(shown.to_lowercase()).or_default();
        if !keys.contains(&key) {
            keys.push(key);
        }
    }

    /// Terminals open in one account: allowed for one, a device is not for
    /// the next
    pub fn turn_on(&mut self, account: Account) {
        if self.account.as_ref() != Some(&account) {
            self.devices.retain(|d| d.state == SshKnown::Blocked);
            self.always_own = false;
        }
        self.account = Some(account);
        self.on = true;
    }
}

#[derive(Clone)]
pub struct Store {
    path: PathBuf,
    nets: BTreeMap<String, Net>,
}

impl Store {
    /// A file that cannot be read allows nobody
    pub fn load(path: PathBuf) -> Self {
        let mut nets: BTreeMap<String, Net> = match std::fs::read(&path) {
            Ok(b) => serde_json::from_slice(&b).unwrap_or_else(|e| {
                tracing::warn!(
                    "reading {}: {e}; nobody may open a terminal",
                    path.display()
                );
                BTreeMap::new()
            }),
            Err(_) => BTreeMap::new(),
        };
        for n in nets.values_mut() {
            // Up to 1.6 there was no code. Whom the user had allowed stays
            // allowed; an own one may have got in without a question.
            n.devices
                .retain(|d: &Known| d.confirmed || d.state != SshKnown::Own);
            for d in &mut n.devices {
                d.confirmed |= d.state == SshKnown::Allowed;
            }
        }
        Store { path, nets }
    }

    pub fn net(&self, me: &Key) -> Net {
        self.nets.get(&me.to_base64()).cloned().unwrap_or_default()
    }

    /// In force from now on; `copy` is what to save
    pub fn set(&mut self, me: &Key, net: Net) {
        self.nets.insert(me.to_base64(), net);
    }

    /// As it would be with `net`
    pub fn copy(&self, me: &Key, net: Net) -> Store {
        let mut copy = self.clone();
        copy.set(me, net);
        copy
    }

    /// Only these registrations are left: what to save, if that is a change
    pub fn keep(&mut self, mine: &[Key]) -> Option<Store> {
        let before = self.nets.len();
        let mine: Vec<String> = mine.iter().map(Key::to_base64).collect();
        self.nets.retain(|k, _| mine.contains(k));
        (self.nets.len() != before).then(|| self.clone())
    }

    /// Without the file nobody is let in after a restart
    pub fn remove_file(&self) -> std::io::Result<()> {
        match std::fs::remove_file(&self.path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    pub fn save(&self) -> Result<()> {
        use std::io::Write;
        let tmp = self.path.with_extension("json.tmp");
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
        let write = || -> std::io::Result<()> {
            let mut f = opts.open(&tmp)?;
            f.write_all(&serde_json::to_vec_pretty(&self.nets)?)?;
            f.sync_all()?;
            std::fs::rename(&tmp, &self.path)
        };
        write().with_context(|| format!("writing {}", self.path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(n: u8, own: bool, may_ask: bool) -> SshPeer {
        SshPeer {
            key: Key([n; 32]),
            ip: std::net::Ipv4Addr::new(100, 64, 0, n),
            name: format!("device-{n}"),
            hostname: format!("Device {n}"),
            own,
            guest: !own,
            may_ask,
            takes: true,
        }
    }

    fn account(uid: u32) -> Account {
        Account {
            name: format!("user{uid}"),
            uid,
            sid: None,
        }
    }

    #[test]
    fn everything_is_off_until_chosen_and_a_block_wins() {
        let (mine, guest) = (peer(2, true, true), peer(3, false, false));
        let mut n = Net::default();
        assert_eq!(n.verdict(&mine), Verdict::Refuse, "off");
        n.turn_on(account(501));
        assert_eq!(n.verdict(&mine), Verdict::Ask);
        assert_eq!(n.verdict(&guest), Verdict::Refuse, "its groups");
        n.allow(mine.key, &mine.name);
        assert_eq!(n.verdict(&mine), Verdict::Open);
        let renewed = SshPeer {
            key: Key([9; 32]),
            ..mine.clone()
        };
        assert_eq!(n.verdict(&renewed), Verdict::Ask, "the key counts");
        assert!(n.renamed(&renewed) && !n.renamed(&mine));
        assert!(!n.once_for_all(&mine));
        // Also once the first is here under another name, which the server
        // could give it for a moment
        let mut moved = n.clone();
        let other = SshPeer {
            name: "else".into(),
            ..mine.clone()
        };
        moved.used(&other, 1);
        moved.used(&other, 2);
        assert!(moved.renamed(&renewed) && moved.known(&mine.key).unwrap().name == "else");
        moved.used(&mine, 3);
        assert_eq!(moved.known(&mine.key).unwrap().decided_as, None);

        n.always_own(true);
        assert_eq!(n.verdict(&renewed), Verdict::Ask, "the server's word");
        n.allow_own(renewed.key, &renewed.name);
        assert_eq!(n.verdict(&renewed), Verdict::Open);
        let friend = peer(4, false, true);
        assert_eq!(n.verdict(&friend), Verdict::Ask, "only the own ones");
        n.block(mine.key, &mine.name);
        assert_eq!(n.verdict(&mine), Verdict::Refuse, "whatever else says yes");
        n.forget(&mine.key);
        n.always_own(false);
        assert_eq!(n.verdict(&mine), Verdict::Ask);
        // Left its group
        n.allow(mine.key, &mine.name);
        assert_eq!(n.verdict(&peer(2, false, false)), Verdict::Refuse);
    }

    /// Which devices are the user's own, the server says. One that is taken
    /// over, or lies, could add a device and call it that.
    #[test]
    fn the_servers_word_lets_nobody_in() {
        let (seen, new) = (peer(2, true, true), peer(4, true, true));
        let mut n = Net::default();
        n.turn_on(account(501));
        n.always_own(true);
        assert_eq!(n.verdict(&seen), Verdict::Ask);
        n.used(&seen, 1);
        assert_eq!(n.verdict(&seen), Verdict::Ask, "nor having been here");
        assert!(n.once_for_all(&seen));
        n.allow_own(seen.key, &seen.name);
        assert_eq!(n.verdict(&seen), Verdict::Open);
        assert_eq!(n.verdict(&new), Verdict::Ask);
        let left = peer(2, false, true);
        assert_eq!(n.verdict(&left), Verdict::Ask, "no longer an own one");
        assert!(!n.once_for_all(&left));
        // What was let in as an own one goes with the switch
        n.always_own(false);
        assert_eq!(n.verdict(&seen), Verdict::Ask);
        assert!(n.confirmed(&seen.key), "without a code, though");
        n.always_own(true);
        assert_eq!(n.verdict(&seen), Verdict::Ask, "nor back with it");
    }

    /// Up to 1.6 a device was remembered as an own one without a question
    #[test]
    fn those_nobody_was_asked_about_are_asked_about_now() {
        let (me, a, b) = (Key([1; 32]), peer(2, true, true), peer(3, true, true));
        let mut n = Net::default();
        n.turn_on(account(501));
        n.always_own(true);
        n.allow_own(a.key, &a.name);
        n.allow_own(b.key, &b.name);
        let path = std::env::temp_dir().join(format!("retail-ssh-own-{}", std::process::id()));
        let mut s = Store::load(path.clone());
        s.set(&me, n);
        s.save().unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        // As the earlier version wrote the first of them
        std::fs::write(&path, text.replacen("\"confirmed\": true,", "", 1)).unwrap();
        let n = Store::load(path.clone()).net(&me);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(n.verdict(&a), Verdict::Ask);
        assert_eq!(n.verdict(&b), Verdict::Open);
    }

    #[test]
    fn asking_again_wins_over_always() {
        let mine = peer(2, true, true);
        let mut n = Net::default();
        n.turn_on(account(501));
        n.always_own(true);
        for block in [true, false] {
            if block {
                n.block(mine.key, &mine.name);
            } else {
                n.allow(mine.key, &mine.name);
            }
            n.forget(&mine.key);
            assert_eq!(n.verdict(&mine), Verdict::Ask, "{block}");
            assert!(!n.confirmed(&mine.key));
        }
        assert!(n.devices.is_empty());
    }

    #[test]
    fn a_code_is_compared_once_for_each_key() {
        let (once, blocked) = (peer(2, true, true), peer(3, true, true));
        let mut n = Net::default();
        n.turn_on(account(501));
        n.confirm(once.key, &once.name);
        assert_eq!(n.verdict(&once), Verdict::Ask);
        n.block(blocked.key, &blocked.name);
        assert!(!n.confirmed(&blocked.key), "nobody has compared anything");
        let before = n.clone();
        n.confirm(blocked.key, &blocked.name);
        assert!(n.blocks(&blocked.key) && !n.gives_more_than(&before));
        n.allow(once.key, &once.name);
        n.block(once.key, &once.name);
        assert!(n.confirmed(&once.key));
        // In another account nothing of this counts
        n.on = false;
        n.turn_on(account(502));
        assert_eq!(n.verdict(&once), Verdict::Refuse);
    }

    #[test]
    fn set_up_anew_the_old_one_is_out() {
        let (old, new) = (peer(2, true, true), peer(3, true, true));
        let mut n = Net::default();
        n.turn_on(account(501));
        n.allow(old.key, "laptop");
        n.block(Key([4; 32]), "laptop");
        n.allow(new.key, "laptop");
        assert_eq!(n.verdict(&old), Verdict::Ask);
        assert!(n.blocks(&Key([4; 32])) && n.devices.len() == 2);
        // Its name follows the network's
        n.used(&new, 5);
        let d = n.known(&new.key).unwrap();
        assert_eq!((d.name.as_str(), d.last_used), ("device-3", Some(5)));
    }

    #[test]
    fn another_device_under_a_known_name_is_noticed() {
        let (a, b) = (Key([2; 32]), Key([3; 32]));
        let names = |n: &[&str]| n.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        let mut n = Net::default();
        n.note_opened(a, &names(&["mini"]), "Mini");
        assert_eq!(n.other_before(&a, &names(&["mini"]), Some("Mini")), None);
        let other = |names: &[String], shown| n.other_before(&b, names, shown);
        assert_eq!(other(&names(&["mini"]), None).unwrap(), "mini");
        assert_eq!(other(&names(&["x", "mini"]), None).unwrap(), "mini");
        // Chosen in the app, which shows what it calls itself
        assert_eq!(other(&names(&["mini-2"]), Some("mini")).unwrap(), "mini");
        assert_eq!(other(&names(&["mini-2"]), None), None);
        // Two may honestly have one name: each is asked about once
        n.note_opened(b, &names(&["mini-2"]), "mini");
        for (key, name) in [(a, "mini"), (b, "mini-2"), (a, "mini")] {
            assert_eq!(n.other_before(&key, &names(&[name]), Some("mini")), None);
        }
    }

    #[test]
    fn what_lets_in_more_is_told_from_what_takes_away() {
        let mut n = Net::default();
        n.turn_on(account(501));
        n.allow(Key([2; 32]), "laptop");
        n.block(Key([3; 32]), "lost");
        type Change = fn(&mut Net);
        let gives: [Change; 5] = [
            |n| n.always_own(true),
            |n| n.allow(Key([4; 32]), "new"),
            |n| n.allow(Key([3; 32]), "lost"),
            |n| n.forget(&Key([3; 32])),
            |n| n.turn_on(account(502)),
        ];
        for (i, change) in gives.into_iter().enumerate() {
            let mut after = n.clone();
            change(&mut after);
            assert!(after.gives_more_than(&n), "{i}");
        }
        let takes: [Change; 4] = [
            |n| n.on = false,
            |n| n.block(Key([2; 32]), "laptop"),
            |n| n.forget(&Key([2; 32])),
            |n| n.block(Key([5; 32]), "guest"),
        ];
        // The same with one's own devices always let in
        let mut always = n.clone();
        always.always_own(true);
        always.devices.push(Known {
            key: Key([7; 32]),
            name: "own".into(),
            decided_as: None,
            state: SshKnown::Own,
            confirmed: true,
            last_used: None,
        });
        let more: [Change; 3] = [
            |n| n.always_own(false),
            |n| n.forget(&Key([7; 32])),
            |n| n.block(Key([7; 32]), "own"),
        ];
        let takes = (takes.into_iter().map(|c| (&n, c)))
            .chain(takes.into_iter().chain(more).map(|c| (&always, c)));
        for (i, (before, change)) in takes.enumerate() {
            let mut after = before.clone();
            change(&mut after);
            assert!(!after.gives_more_than(before), "{i}");
            assert!(before.gives_more_than(&after), "{i}");
        }
        let mut again = always.clone();
        again.forget(&Key([3; 32]));
        assert!(again.gives_more_than(&always), "asked about, not refused");
        let mut same = n.clone();
        same.opened.insert("mini".into(), Key([6; 32]));
        assert!(!same.gives_more_than(&n) && !n.gives_more_than(&same));
    }

    #[test]
    fn another_account_starts_with_nobody_allowed() {
        let mut n = Net::default();
        n.turn_on(account(501));
        n.always_own(true);
        n.allow(Key([2; 32]), "laptop");
        n.block(Key([3; 32]), "lost");
        n.on = false;
        n.turn_on(account(501));
        assert!(n.known(&Key([2; 32])).is_some() && n.always_own);
        n.turn_on(account(502));
        assert!(n.known(&Key([2; 32])).is_none() && !n.always_own);
        assert!(n.blocks(&Key([3; 32])), "a block stays");
    }

    #[test]
    fn each_network_has_its_own_and_a_broken_file_allows_nobody() {
        let dir = std::env::temp_dir().join(format!("retail-ssh-store-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("ssh.json");
        let (home, work) = (Key([1; 32]), Key([2; 32]));
        let mut s = Store::load(path.clone());
        let mut n = Net::default();
        n.turn_on(account(501));
        s.set(&home, n.clone());
        s.save().unwrap();
        let mut s = Store::load(path.clone());
        assert!(s.net(&home) == n && !s.net(&work).on);
        s.keep(&[work]).unwrap().save().unwrap();
        assert!(s.keep(&[work]).is_none());
        assert!(!Store::load(path.clone()).net(&home).on, "left the network");
        std::fs::write(&path, b"{").unwrap();
        assert!(!Store::load(path).net(&home).on);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
