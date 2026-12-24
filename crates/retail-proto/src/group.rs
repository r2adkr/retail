//! Groups of devices, and what being in one allows.
//!
//! A device is in any number of groups, which only add up: it may do whatever
//! one of them allows. No group forbids anything, so two never contradict
//! each other, and a device in none may do nothing but answer. Access rules
//! (`acl.rs`), where there are any, narrow what groups allow.

use serde::{Deserialize, Serialize};

/// The administrator's own devices: every one of them may do everything
pub const MINE: i64 = 1;
/// Devices of others. At first they reach nothing.
pub const GUESTS: i64 = 2;

/// Longest name, in characters
pub const MAX_NAME: usize = 40;
/// What programs call the two that always exist, in each language and in
/// lower case: a group that looks like one of them would be taken for it
pub const BUILT_IN_NAMES: [&str; 10] = [
    "my devices",
    "내 기기",
    "自分のデバイス",
    "我的设备",
    "mis dispositivos",
    "guests",
    "손님",
    "ゲスト",
    "访客",
    "invitados",
];
/// More than anyone needs, and few enough for every list and netmap
pub const MAX_GROUPS: usize = 50;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Group {
    /// `MINE`, `GUESTS`, or that of a group the administrator made. 0 asks
    /// for a new one.
    #[serde(default)]
    pub id: i64,
    /// Empty for the two that always exist, which each program names in the
    /// user's language
    #[serde(default)]
    pub name: String,
    /// Devices its members may connect to
    #[serde(default)]
    pub reach: Reach,
    /// They may offer those devices files; the receiving user still decides
    #[serde(default)]
    pub files: bool,
    /// They may use the internet through those devices that are exit nodes
    #[serde(default)]
    pub exit_node: bool,
    /// They may ask those devices for a terminal (SSH); the receiving user
    /// still decides
    #[serde(default)]
    pub ssh: bool,
}

/// Devices, listed or by group
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reach {
    /// Every device, those that join later too
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub all: bool,
    /// The devices of these groups
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<i64>,
    /// These devices
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nodes: Vec<i64>,
}

impl Reach {
    pub fn none(&self) -> bool {
        !self.all && self.groups.is_empty() && self.nodes.is_empty()
    }

    /// Whether it covers the device `id`, which is in `groups`
    pub fn covers(&self, id: i64, groups: &[i64]) -> bool {
        self.all || self.nodes.contains(&id) || self.groups.iter().any(|g| groups.contains(g))
    }
}

/// What one device may do with another, beyond answering it
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Grant {
    pub connect: bool,
    pub files: bool,
    pub exit_node: bool,
    pub ssh: bool,
}

impl Group {
    /// One that always exists, and cannot be deleted or renamed
    pub fn built_in(&self) -> bool {
        matches!(self.id, MINE | GUESTS)
    }

    /// Those a network has from the start
    pub fn defaults() -> Vec<Group> {
        vec![
            Group {
                id: MINE,
                reach: Reach {
                    all: true,
                    ..Default::default()
                },
                files: true,
                exit_node: true,
                ssh: true,
                ..Default::default()
            },
            Group {
                id: GUESTS,
                files: true,
                ..Default::default()
            },
        ]
    }
}

/// What members of `member_of` may do with the device `id`, which is in
/// `groups`: everything any of their groups allows
pub fn grant(all: &[Group], member_of: &[i64], id: i64, groups: &[i64]) -> Grant {
    let mut out = Grant::default();
    for g in all {
        if member_of.contains(&g.id) && g.reach.covers(id, groups) {
            out.connect = true;
            out.files |= g.files;
            out.exit_node |= g.exit_node;
            out.ssh |= g.ssh;
        }
    }
    out
}

/// A choice from a list that others may change meanwhile: `now`, but for what
/// was put in and taken out since it was `opened`
pub fn merged_ids(opened: &[i64], mine: &[i64], now: &[i64]) -> Vec<i64> {
    let added = (mine.iter()).filter(|id| !opened.contains(id) && !now.contains(id));
    let mut out: Vec<i64> = (now.iter())
        .filter(|id| mine.contains(id) || !opened.contains(id))
        .copied()
        .collect();
    out.extend(added);
    out
}

/// A usable name for a group: not empty, not too long, not another's, and
/// nothing a command line would take for something else
pub fn check_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.chars().count() > MAX_NAME || name.chars().any(char::is_control) {
        return Err(format!("a group name is 1 to {MAX_NAME} characters"));
    }
    let lower = name.to_lowercase();
    let reserved = ["mine", "guest", "all", "none"];
    if reserved.contains(&lower.as_str()) || BUILT_IN_NAMES.contains(&lower.as_str()) {
        return Err(format!("{name:?} means something else already"));
    }
    if name.parse::<i64>().is_ok() {
        return Err(format!("{name:?} means something else already"));
    }
    if name.contains(',') || name.trim() != name {
        return Err("a group name has no commas, nor spaces around it".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_add_up_and_never_take_away() {
        let mut all = Group::defaults();
        let to = |reach, files, exit_node, ssh, id| Group {
            id,
            name: format!("g{id}"),
            reach,
            files,
            exit_node,
            ssh,
        };
        // Games: device 7 only. Office: the devices of group 11, exit and
        // terminals included.
        all.push(to(
            Reach {
                nodes: vec![7],
                ..Default::default()
            },
            false,
            false,
            false,
            10,
        ));
        all.push(to(
            Reach {
                groups: vec![11],
                ..Default::default()
            },
            false,
            true,
            true,
            11,
        ));
        let full = Grant {
            connect: true,
            files: true,
            exit_node: true,
            ssh: true,
        };
        assert_eq!(grant(&all, &[MINE], 7, &[GUESTS]), full);
        assert_eq!(grant(&all, &[GUESTS], 7, &[MINE]), Grant::default());
        assert_eq!(grant(&all, &[], 7, &[MINE]), Grant::default());
        let connect = Grant {
            connect: true,
            ..Default::default()
        };
        // What a group allows holds only for the devices it reaches: guests'
        // files stay out of 7, which only the games group reaches
        assert_eq!(grant(&all, &[GUESTS, 10], 7, &[MINE]), connect);
        assert_eq!(grant(&all, &[GUESTS, 10], 8, &[MINE]), Grant::default());
        let office = Grant {
            connect: true,
            exit_node: true,
            ssh: true,
            files: false,
        };
        assert_eq!(grant(&all, &[10, 11], 7, &[11]), office);
        assert_eq!(grant(&all, &[GUESTS, MINE], 7, &[]), full);
        // A group that is gone allows nothing
        assert_eq!(grant(&all, &[99], 7, &[MINE]), Grant::default());
    }

    #[test]
    fn a_choice_keeps_what_others_changed() {
        assert_eq!(merged_ids(&[1, 2], &[2, 3], &[1, 2, 4]), [2, 4, 3]);
        assert_eq!(
            merged_ids(&[1], &[1], &[]),
            [0i64; 0],
            "gone, and not touched here"
        );
        assert_eq!(merged_ids(&[], &[5], &[5]), [5]);
    }

    #[test]
    fn names_are_usable_everywhere() {
        for ok in ["Games", "우리 가족", "dev-2"] {
            check_name(ok).unwrap();
        }
        for bad in [
            "",
            "Mine",
            "guest",
            "MY Devices",
            "내 기기",
            "12",
            "a,b",
            " x",
            "a\nb",
        ] {
            assert!(check_name(bad).is_err(), "{bad:?}");
        }
        assert!(check_name(&"가".repeat(MAX_NAME)).is_ok());
        assert!(check_name(&"가".repeat(MAX_NAME + 1)).is_err());
    }
}
