use nuee_proto::link::DEFAULT_BASE;
use nuee_proto::*;

fn node(n: u8) -> NodeKey {
    NodeKey::from_bytes(&[n; 32])
}

fn group_key(n: u8) -> SigningKey {
    SigningKey::derive(&[n; 32], KEY_GROUP)
}

fn member(n: u8, keeper_rank: Option<u16>) -> Member {
    Member {
        id: node(n).public(),
        key: node(n).key_id(),
        name: BoundedString::try_from("machine").unwrap(),
        worker: true,
        store: false,
        keeper_rank,
    }
}

fn roster(revision: u64, members: Vec<Member>) -> Roster {
    Roster {
        version: PROTO_VERSION,
        group: group_key(1).id(),
        name: BoundedString::try_from("lab").unwrap(),
        revision,
        members: members.try_into().unwrap(),
    }
}

#[test]
fn a_signed_roster_opens_with_the_group_key_only() {
    let r = roster(1, vec![member(2, Some(0))]);
    let signed = r.sign(&group_key(1)).unwrap();
    assert_eq!(signed.open(&group_key(1).id()).unwrap(), r);
    assert!(matches!(
        signed.open(&group_key(9).id()),
        Err(RosterError::BadSignature)
    ));
}

#[test]
fn a_roster_with_a_swapped_key_or_signature_is_refused() {
    let r = roster(1, vec![member(2, Some(0))]);
    let signed = r.sign(&group_key(1)).unwrap();
    let mut other = r.clone();
    other.group = group_key(9).id();
    let by_other = other.sign(&group_key(9)).unwrap();
    let mut t = signed.clone();
    t.key = by_other.key.clone();
    assert!(matches!(
        t.open(&group_key(1).id()),
        Err(RosterError::BadSignature)
    ));
    let mut t = signed.clone();
    t.sig = by_other.sig.clone();
    assert!(matches!(
        t.open(&group_key(1).id()),
        Err(RosterError::BadSignature)
    ));
    let bytes = encode(&signed).unwrap();
    assert_eq!(decode::<SignedRoster>(&bytes).unwrap(), signed);
}

#[test]
fn only_the_group_key_can_sign() {
    let r = roster(1, vec![member(2, Some(0))]);
    assert!(matches!(
        r.sign(&group_key(2)),
        Err(RosterError::WrongGroup)
    ));
}

#[test]
fn a_tampered_roster_is_refused() {
    let mut signed = roster(1, vec![member(2, Some(0))])
        .sign(&group_key(1))
        .unwrap();
    let mut bytes = signed.bytes.as_slice().to_vec();
    let last = bytes.len() - 1;
    bytes[last] ^= 1;
    signed.bytes = bytes.try_into().unwrap();
    assert!(matches!(
        signed.open(&group_key(1).id()),
        Err(RosterError::BadSignature)
    ));
}

#[test]
fn inconsistent_rosters_are_refused() {
    let no_keeper = roster(1, vec![member(2, None)]);
    let twice = roster(1, vec![member(2, Some(0)), member(2, None)]);
    let same_rank = roster(1, vec![member(2, Some(0)), member(3, Some(0))]);
    for r in [no_keeper, twice, same_rank] {
        assert!(matches!(r.check(), Err(RosterError::Invalid(_))));
        assert!(r.sign(&group_key(1)).is_err());
    }
}

#[test]
fn keepers_come_preferred_first() {
    let r = roster(
        1,
        vec![member(2, Some(5)), member(3, None), member(4, Some(1))],
    );
    let ids: Vec<_> = r.keepers().iter().map(|m| m.id).collect();
    assert_eq!(ids, vec![node(4).public(), node(2).public()]);
}

#[test]
fn an_old_roster_cannot_replace_a_newer_one() {
    let old = roster(1, vec![member(2, Some(0))]);
    let new = roster(2, vec![member(3, Some(0))]);
    assert!(new.replaces(&old));
    assert!(!old.replaces(&new));
    assert!(!new.replaces(&new));
    let mut other_group = roster(3, vec![member(3, Some(0))]);
    other_group.group = group_key(8).id();
    assert!(!other_group.replaces(&old));
}

fn group_link(bootstrap: Vec<Provider>) -> Link {
    Link::Group(GroupLink {
        group: group_key(1).id(),
        secret: [4; 16],
        bootstrap: bootstrap.try_into().unwrap(),
    })
}

fn provider(n: u8) -> Provider {
    Provider {
        id: node(n).public(),
        relay: Some(BoundedString::try_from("https://relay.example/").unwrap()),
    }
}

#[test]
fn a_group_link_round_trips() {
    let link = group_link(vec![provider(2), provider(3)]);
    let url = link.to_url(DEFAULT_BASE);
    assert!(url.contains("#/G/"));
    assert_eq!(Link::parse(&url).unwrap(), link);
    assert_eq!(PinLink::parse(&url), Err(LinkError::WrongKind));
}

fn name_link(name: &str, keepers: Vec<Provider>) -> Link {
    Link::Name(NameLink {
        group: group_key(1).id(),
        public: [7; 16],
        name: BoundedString::try_from(name).unwrap(),
        keepers: keepers.try_into().unwrap(),
    })
}

#[test]
fn a_site_name_link_round_trips() {
    let link = name_link("blog", vec![provider(2), provider(3)]);
    let url = link.to_url(DEFAULT_BASE);
    assert!(url.contains("#/N/"));
    assert_eq!(Link::parse(&url).unwrap(), link);
    assert_eq!(PinLink::parse(&url), Err(LinkError::WrongKind));
}

#[test]
fn a_site_name_link_needs_a_keeper_and_a_plain_name() {
    for bad in [
        name_link("blog", Vec::new()),
        name_link("../roster", vec![provider(2)]),
        name_link("Blog", vec![provider(2)]),
    ] {
        assert_eq!(
            Link::parse(&bad.to_url(DEFAULT_BASE)),
            Err(LinkError::Corrupt)
        );
    }
}

#[test]
fn the_secret_of_visitors_opens_nothing_else() {
    let link = GroupLink {
        group: group_key(1).id(),
        secret: [4; 16],
        bootstrap: vec![provider(2)].try_into().unwrap(),
    };
    assert_ne!(link.public_secret(), link.admin_secret());
    assert_ne!(link.public_secret(), link.swarm_secret());
    assert_ne!(link.public_secret(), link.secret);
}

#[test]
fn a_group_link_with_no_machine_is_corrupt() {
    let url = group_link(Vec::new()).to_url(DEFAULT_BASE);
    assert_eq!(Link::parse(&url), Err(LinkError::Corrupt));
}

#[test]
fn a_group_link_stays_small_enough_for_a_qr_code() {
    let link = group_link(vec![provider(2), provider(3), provider(4), provider(5)]);
    // A version 25 QR code at level M holds about 1 000 alphanumeric characters.
    assert!(link.to_url(DEFAULT_BASE).len() < 1_000);
}
