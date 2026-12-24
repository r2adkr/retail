//! What each device may send to each other device: what groups allow
//! (`retail_proto::group`), narrowed by the access rules, if any
//! (`retail_proto::acl`).

use retail_proto::acl::{Accept, AclPolicy, PortRule};
use retail_proto::group::{self, Grant, Group};

/// A device as groups and rules see it
#[derive(Clone, Copy)]
pub struct Member<'a> {
    pub id: i64,
    pub tags: &'a [String],
    pub groups: &'a [i64],
}

pub struct Access<'a> {
    pub groups: &'a [Group],
    pub policy: Option<&'a AclPolicy>,
}

/// What a device gets about a peer
#[derive(Debug, PartialEq)]
pub struct View {
    /// What it accepts from the peer
    pub accept: Accept,
    /// The peer may offer it files
    pub files: bool,
    /// The peer may use it as an exit node
    pub exit_node: bool,
    /// The peer may ask it for a terminal
    pub ssh: bool,
    /// The same four the other way
    pub to_all: bool,
    /// It takes something from the viewer, be it one port
    pub to_any: bool,
    pub to_files: bool,
    pub to_exit_node: bool,
    pub to_ssh: bool,
}

impl Access<'_> {
    fn grant(&self, receiver: &Member, sender: &Member) -> Grant {
        group::grant(self.groups, sender.groups, receiver.id, receiver.groups)
    }

    /// What `receiver` takes from `sender`: `None` if nothing
    pub fn accept(&self, receiver: &Member, sender: &Member) -> Option<Accept> {
        if !self.grant(receiver, sender).connect {
            return None;
        }
        accept(self.policy, receiver, sender)
    }

    /// What `viewer` gets about `peer`, `None` if they may not talk at all. A
    /// peer that may not start anything towards it still gets to answer.
    pub fn view(&self, viewer: &Member, peer: &Member) -> Option<View> {
        let from = self.accept(viewer, peer);
        let to = self.accept(peer, viewer);
        if from.is_none() && to.is_none() {
            return None;
        }
        Some(self.answers(viewer, peer, from, to))
    }

    /// For two that may not talk, but whose tunnel carries what others say
    pub fn carrier(&self, viewer: &Member, peer: &Member) -> View {
        self.answers(viewer, peer, None, None)
    }

    fn answers(
        &self,
        viewer: &Member,
        peer: &Member,
        from: Option<Accept>,
        to: Option<Accept>,
    ) -> View {
        let (g_from, g_to) = (self.grant(viewer, peer), self.grant(peer, viewer));
        let takes = |a: &Option<Accept>, port| match a {
            Some(Accept::All) => true,
            Some(Accept::Ports { ports }) => ports.iter().any(|p| p.matches(6, port)),
            None => false,
        };
        View {
            files: g_from.files,
            // Internet traffic is not the rules' business, only the groups'
            exit_node: g_from.exit_node,
            // The filter turns away a new one without a rule, but only this
            // ends one that is open
            ssh: g_from.ssh && takes(&from, retail_proto::SSH_PORT),
            to_all: to == Some(Accept::All),
            to_any: to.is_some(),
            to_files: g_to.files && takes(&to, retail_proto::FILE_PORT),
            to_exit_node: g_to.exit_node,
            to_ssh: g_to.ssh && takes(&to, retail_proto::SSH_PORT),
            accept: from.unwrap_or(Accept::Ports { ports: Vec::new() }),
        }
    }
}

fn selects(selector: &str, m: &Member) -> bool {
    let s = selector.trim();
    if s == "*" {
        return true;
    }
    if let Some(tag) = s.strip_prefix("tag:") {
        return m.tags.iter().any(|t| t == tag);
    }
    s.strip_prefix("id:").and_then(|id| id.parse::<i64>().ok()) == Some(m.id)
}

/// What the rules let `receiver` take from `sender`: `None` if nothing
fn accept(policy: Option<&AclPolicy>, receiver: &Member, sender: &Member) -> Option<Accept> {
    let Some(policy) = policy else {
        return Some(Accept::All);
    };
    let mut ports: Vec<PortRule> = Vec::new();
    let mut any = false;
    for rule in &policy.rules {
        if rule.from.iter().any(|s| selects(s, sender))
            && rule.to.iter().any(|s| selects(s, receiver))
        {
            any = true;
            if rule.ports.is_empty() {
                return Some(Accept::All);
            }
            for p in &rule.ports {
                match PortRule::parse(p) {
                    Ok(r) if r == PortRule::ANY => return Some(Accept::All),
                    Ok(r) if !ports.contains(&r) => ports.push(r),
                    _ => {}
                }
            }
        }
    }
    any.then_some(Accept::Ports { ports })
}

#[cfg(test)]
mod tests {
    use super::*;
    use retail_proto::acl::AclRule;

    fn m(id: i64, tags: &[String]) -> Member<'_> {
        Member {
            id,
            tags,
            groups: &[group::MINE],
        }
    }

    fn view(policy: Option<&AclPolicy>, viewer: &Member, peer: &Member) -> Option<Accept> {
        let access = Access {
            groups: &Group::defaults(),
            policy,
        };
        access.view(viewer, peer).map(|v| v.accept)
    }

    #[test]
    fn no_policy_lets_everyone_in() {
        assert_eq!(accept(None, &m(1, &[]), &m(2, &[])), Some(Accept::All));
    }

    #[test]
    fn rules_are_directional_and_by_port() {
        let servers = vec!["server".to_string()];
        let none: Vec<String> = Vec::new();
        let policy = AclPolicy {
            rules: vec![
                AclRule {
                    from: vec!["*".into()],
                    to: vec!["tag:server".into()],
                    ports: vec!["tcp:443".into(), "icmp".into()],
                },
                AclRule {
                    from: vec!["id:1".into()],
                    to: vec!["id:2".into()],
                    ports: vec![],
                },
            ],
        };
        let (laptop, server, phone) = (m(1, &none), m(3, &servers), m(4, &none));
        // Anyone may reach the server on 443 and ping it
        let Some(Accept::Ports { ports }) = accept(Some(&policy), &server, &phone) else {
            panic!()
        };
        assert!(ports.iter().any(|p| p.matches(6, 443)) && ports.iter().any(|p| p.matches(1, 0)));
        assert!(!ports.iter().any(|p| p.matches(6, 22)));
        // The server may only answer the phone
        assert_eq!(
            view(Some(&policy), &phone, &server),
            Some(Accept::Ports { ports: vec![] })
        );
        // Phones do not see each other
        assert_eq!(view(Some(&policy), &phone, &m(5, &none)), None);
        // id:1 reaches id:2 on everything
        assert_eq!(
            accept(Some(&policy), &m(2, &none), &laptop),
            Some(Accept::All)
        );
        // A rule with `*` ports is the same as none
        let star = AclPolicy {
            rules: vec![AclRule {
                from: vec!["*".into()],
                to: vec!["*".into()],
                ports: vec!["*".into()],
            }],
        };
        assert_eq!(accept(Some(&star), &laptop, &phone), Some(Accept::All));
        // An empty policy isolates everyone
        assert_eq!(view(Some(&AclPolicy::default()), &laptop, &phone), None);
    }
    #[test]
    fn groups_decide_and_rules_only_narrow() {
        let mut groups = Group::defaults();
        groups[1].reach.nodes = vec![2];
        // Made by the administrator, for terminals on the desk
        groups.push(Group {
            id: 10,
            ssh: true,
            ..groups[1].clone()
        });
        let at = |id, groups| Member {
            id,
            tags: &[],
            groups,
        };
        let (host, desk) = (at(1, &[group::MINE]), at(2, &[group::MINE]));
        let guest = at(3, &[group::GUESTS]);
        let replies = Accept::Ports { ports: vec![] };
        let access = Access {
            groups: &groups,
            policy: None,
        };
        let v = access.view(&host, &desk).unwrap();
        assert_eq!(v.accept, Accept::All);
        assert!(v.files && v.exit_node && v.to_all && v.to_files && v.to_exit_node);
        assert!(v.ssh && v.to_ssh);
        // The guest reaches the desk, but not the internet through it
        let v = access.view(&desk, &guest).unwrap();
        assert_eq!(v.accept, Accept::All);
        assert!(v.files && !v.exit_node && v.to_files && v.to_exit_node);
        assert!(!v.ssh && v.to_ssh);
        // The host reaches the guest, which may only answer
        let v = access.view(&host, &guest).unwrap();
        assert_eq!(v.accept, replies);
        assert!(!v.files && !v.exit_node && v.to_files);
        assert!(!v.ssh && v.to_ssh);
        let v = access.view(&guest, &host).unwrap();
        assert_eq!(v.accept, Accept::All);
        assert!(!v.to_all && !v.to_files && !v.to_exit_node && !v.to_ssh);
        // A helper opens terminals on the desk, and only there
        let helper = at(5, &[10]);
        assert!(access.view(&desk, &helper).unwrap().ssh);
        assert!(access.view(&helper, &desk).unwrap().to_ssh);
        assert!(!access.view(&host, &helper).unwrap().ssh);
        assert!(!access.view(&helper, &host).unwrap().to_ssh);
        // Guests, or devices in no group, do not see each other
        assert_eq!(access.view(&guest, &at(4, &[group::GUESTS])), None);
        assert_eq!(access.view(&guest, &at(4, &[])), None);

        // A rule for everyone gives the guest nothing its group does not
        let web = AclPolicy {
            rules: vec![AclRule {
                from: vec!["*".into()],
                to: vec!["*".into()],
                ports: vec!["tcp:443".into()],
            }],
        };
        let access = Access {
            groups: &groups,
            policy: Some(&web),
        };
        assert_eq!(access.view(&host, &guest).unwrap().accept, replies);
        let v = access.view(&desk, &guest).unwrap();
        assert!(matches!(v.accept, Accept::Ports { ports } if ports.len() == 1));
        let v = access.view(&host, &desk).unwrap();
        assert!(!v.to_all && !v.to_files && !v.to_ssh, "443 only");
        assert!(!v.ssh, "nor may the desk ask");
        // Files and terminals each need a rule for their port
        for (port, to_ssh) in [
            (retail_proto::FILE_PORT, false),
            (retail_proto::SSH_PORT, true),
        ] {
            let one = AclPolicy {
                rules: vec![AclRule {
                    from: vec!["*".into()],
                    to: vec!["*".into()],
                    ports: vec![format!("tcp:{port}")],
                }],
            };
            let access = Access {
                groups: &groups,
                policy: Some(&one),
            };
            let v = access.view(&host, &desk).unwrap();
            assert_eq!((v.to_files, v.to_ssh, v.ssh), (!to_ssh, to_ssh, to_ssh));
        }
    }
}
