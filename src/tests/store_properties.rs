use crate::{
    kernel::{Kind, Principal},
    store::{PostInput, Store},
};
use std::path::Path;
use uuid::Uuid;

fn principal(name: &str) -> Principal {
    Principal::parse(&format!("pi:{name}")).unwrap()
}
fn input(target: &str, mentions: &[&str]) -> PostInput {
    PostInput {
        id: Uuid::new_v4(),
        target: target.into(),
        body: "literal @somebody\nwork".into(),
        mentions: mentions.iter().map(|s| s.to_string()).collect(),
        reply_to: None,
        watch: false,
    }
}
fn join(store: &mut Store, who: &Principal, room: &str) -> String {
    store.join(who, room, 10, false).unwrap()["address"]
        .as_str()
        .unwrap()
        .into()
}

#[test]
fn attention_pages_are_scoped_prefixes_across_room_membership_changes() {
    for mask in 0..16 {
        let (a, b, c) = (principal("a"), principal("b"), principal("c"));
        let mut store = Store::open(Path::new(":memory:")).unwrap();
        let mut expected = Vec::new();
        for room in ["red", "blue"] {
            join(&mut store, &a, room);
        }
        let b_address = join(&mut store, &b, "red");
        assert_eq!(join(&mut store, &b, "blue"), b_address);
        join(&mut store, &c, "blue");
        for index in 0..4 {
            let room = if mask & (1 << index) == 0 {
                "red"
            } else {
                "blue"
            };
            let request = input(room, &[&b_address]);
            expected.push((room, request.id.to_string()));
            store.post(&a, request, 12, false).unwrap();
        }
        let (old, old_token) = store.peek(&b, 1).unwrap();
        assert_eq!(old.page.items[0].id, expected[0].1);
        assert_eq!(
            store.accept(&c, &old_token, 13).unwrap_err().kind,
            Kind::PermissionDenied
        );
        store.leave(&b, "red", 14, false).unwrap();
        assert_eq!(
            store.history(Some(&b), "red", 0, 10).unwrap_err().kind,
            Kind::PermissionDenied
        );
        let wanted: Vec<_> = expected
            .iter()
            .filter(|(room, _)| *room == "blue")
            .map(|(_, id)| id)
            .collect();
        assert_eq!(store.unread(&b).unwrap(), wanted.len() as i64);
        assert_eq!(join(&mut store, &b, "red"), b_address);
        assert!(
            store
                .history(Some(&b), "red", 0, 10)
                .unwrap()
                .items
                .iter()
                .any(|post| post.author == "system")
        );
        for id in wanted {
            let (page, token) = store.peek(&b, 1).unwrap();
            assert_eq!(&page.page.items[0].id, id);
            assert_eq!(store.accept(&b, &token, 15).unwrap()["changed"], true);
        }
        assert_eq!(store.unread(&b).unwrap(), 0);
        if mask != 0 {
            assert_eq!(store.accept(&b, &old_token, 16).unwrap()["changed"], false);
        }
        assert_eq!(store.unread(&b).unwrap(), 0);
    }
}

#[test]
fn post_is_atomic_idempotent_and_survives_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("post.db");
    let (a, b, c) = (principal("a"), principal("b"), principal("c"));
    let mut store = Store::open(&path).unwrap();
    join(&mut store, &a, "red");
    let b_address = join(&mut store, &b, "red");
    let c_address = join(&mut store, &c, "elsewhere");
    let before = store.head().unwrap();
    let invalid = input(&format!("@{b_address}"), &[&c_address]);
    assert_eq!(
        store.post(&a, invalid, 20, false).unwrap_err().kind,
        Kind::PermissionDenied
    );
    assert_eq!(store.head().unwrap(), before);
    assert_eq!(
        store.snapshot().unwrap()["rooms"].as_array().unwrap().len(),
        2
    );
    let request = input(&format!("@{b_address}"), &[]);
    assert_eq!(
        store.post(&a, request.clone(), 20, true).unwrap()["changed"],
        true
    );
    assert_eq!(store.head().unwrap(), before);
    let original = store.post(&a, request.clone(), 20, false).unwrap();
    let committed = store.head().unwrap();
    assert!(committed > before);
    drop(store);
    let mut store = Store::open(&path).unwrap();
    let repeat = store.post(&a, request.clone(), 21, false).unwrap();
    assert_eq!(repeat["id"], original["id"]);
    assert_eq!(repeat["duplicate"], true);
    assert_eq!(
        store
            .get(Some(&c), &request.id.to_string())
            .unwrap_err()
            .kind,
        Kind::NotFound
    );
    let mut different = request.clone();
    different.body = "different".into();
    assert_eq!(
        store.post(&a, different, 21, false).unwrap_err().kind,
        Kind::Conflict
    );
    assert_eq!(
        store.post(&c, request, 21, false).unwrap_err().kind,
        Kind::Conflict
    );
    assert_eq!(store.head().unwrap(), committed);
    assert_eq!(store.unread(&b).unwrap(), 1);
}

#[test]
fn notice_follows_grace_and_watch_without_inferring_from_replies() {
    for utterance in [false, true] {
        let (a, b, c) = (principal("a"), principal("b"), principal("c"));
        let mut store = Store::open(Path::new(":memory:")).unwrap();
        let a_address = join(&mut store, &a, "red");
        let b_address = join(&mut store, &b, "red");
        let c_address = join(&mut store, &c, "red");
        join(&mut store, &b, "blue");
        join(&mut store, &c, "blue");
        store.watch(&c, &b_address, false, 10, false).unwrap();
        store
            .post(&a, input("red", &[&b_address]), 20, false)
            .unwrap();
        if utterance {
            store
                .post(&b, input("red", &[&a_address]), 21, false)
                .unwrap();
        }
        store.attached(&b, 30).unwrap();
        store.detached(&b, 40).unwrap();
        store.depart_due(49, 10).unwrap();
        assert_eq!(store.unread(&c).unwrap(), 0);
        store.attached(&b, 49).unwrap();
        store.depart_due(50, 10).unwrap();
        assert_eq!(store.unread(&c).unwrap(), 0);
        store.boot(60).unwrap();
        store.depart_due(70, 10).unwrap();
        store.depart_due(80, 10).unwrap();
        for (room, mentions) in [
            ("red", vec![a_address.as_str(), c_address.as_str()]),
            ("blue", vec![c_address.as_str()]),
        ] {
            let notices: Vec<_> = store
                .history(None, room, 0, 10)
                .unwrap()
                .items
                .into_iter()
                .filter(|p| p.author == "system")
                .collect();
            assert_eq!(notices.len(), 1);
            for recipient in mentions {
                assert!(notices[0].mentions.iter().any(|item| item == recipient));
            }
        }
        store.leave(&b, "red", 81, false).unwrap();
        assert_eq!(store.history(None, "blue", 0, 10).unwrap().items.len(), 1);
        let after = store
            .history(None, "red", 0, 10)
            .unwrap()
            .items
            .pop()
            .unwrap();
        assert!(after.body.contains("left the room"));
        assert!(after.mentions.contains(&a_address));
    }
}

#[test]
fn notice_recipients_match_the_attention_model_after_fetch_and_leave() {
    use crate::kernel::{Position, in_attention};

    for mask in 0..8 {
        let fetched = mask & 1 != 0;
        let watching = mask & 2 != 0;
        let watcher_stays = mask & 4 != 0;
        let (author, bob, watcher) = (principal("author"), principal("bob"), principal("watcher"));
        let mut store = Store::open(Path::new(":memory:")).unwrap();
        let author_address = join(&mut store, &author, "red");
        let bob_address = join(&mut store, &bob, "red");
        let watcher_address = join(&mut store, &watcher, "red");
        let joined = store.head().unwrap();
        let request = store
            .post(&author, input("red", &[&bob_address]), 12, false)
            .unwrap();
        let position = Position {
            rev: request["rev"].as_i64().unwrap(),
            ordinal: request["ordinal"].as_i64().unwrap(),
        };
        let (page, proof) = store.peek(&bob, 1).unwrap();
        if fetched {
            store.accept(&bob, &proof, 13).unwrap();
        }
        let cursor = if fetched { page.upper } else { page.lower };
        if watching {
            store
                .watch(&watcher, &bob_address, false, 14, false)
                .unwrap();
        }
        if !watcher_stays {
            store.leave(&watcher, "red", 15, false).unwrap();
        }
        store.leave(&bob, "red", 16, false).unwrap();
        let notice = store
            .history(Some(&author), "red", 0, 10)
            .unwrap()
            .items
            .pop()
            .unwrap();
        assert_eq!(notice.author, "system");
        assert_eq!(
            notice.mentions.contains(&author_address),
            in_attention(joined.rev, cursor, position)
        );
        assert_eq!(
            notice.mentions.contains(&watcher_address),
            watching && watcher_stays
        );
        assert!(!notice.mentions.contains(&bob_address));
    }
}

#[test]
fn operator_snapshot_fetches_current_state_independent_of_post_history() {
    let mut store = Store::open(Path::new(":memory:")).unwrap();
    let alice = principal("alice");
    join(&mut store, &alice, "red");
    let before = store.snapshot().unwrap();
    for at in 0..6000 {
        store.post(&alice, input("red", &[]), at, false).unwrap();
    }
    let after = store.snapshot().unwrap();
    assert_eq!(before["rooms"], after["rooms"]);
    assert_eq!(before["members"], after["members"]);
    assert!(
        after["watermark"]["rev"].as_i64().unwrap() > before["watermark"]["rev"].as_i64().unwrap()
    );
    assert!(
        serde_json::to_vec(&after).unwrap().len() < 8192,
        "snapshot must be independent of the unbounded post log"
    );
    assert_eq!(store.history(None, "red", 0, 1).unwrap().total, 6000);
}

#[test]
fn permanent_addresses_and_commit_positions_survive_session_rejoins() {
    let mut store = Store::open(Path::new(":memory:")).unwrap();
    let mut issued = std::collections::BTreeSet::new();
    let mut previous = store.head().unwrap();
    for index in 0..64 {
        let who = principal(&format!("session-{index}"));
        let address = join(&mut store, &who, "red");
        assert!(
            issued.insert(address.clone()),
            "a new session re-used {address}"
        );
        let join_position = store.head().unwrap();
        assert!(join_position > previous);
        store.leave(&who, "red", index, false).unwrap();
        let leave_position = store.head().unwrap();
        assert!(leave_position > join_position);
        assert_eq!(join(&mut store, &who, "red"), address);
        let rejoin = store.head().unwrap();
        assert!(rejoin > leave_position);
        let result = store.post(&who, input("red", &[]), index, false).unwrap();
        let id = result["id"].as_str().unwrap();
        let committed = store.head().unwrap();
        assert!(committed > rejoin);
        assert_eq!(
            store.get(Some(&who), id).unwrap()["body"],
            "literal @somebody\nwork"
        );
        previous = committed;
    }
    let facts = store.facts(Default::default(), 1000).unwrap();
    assert!(
        facts
            .windows(2)
            .all(|pair| pair[0].position < pair[1].position)
    );
}

#[test]
fn leave_emits_one_notice_in_the_selected_room() {
    let mut store = Store::open(Path::new(":memory:")).unwrap();
    let (alice, bob) = (principal("alice"), principal("bob"));
    let alice_address = join(&mut store, &alice, "red");
    let bob_address = join(&mut store, &bob, "red");
    join(&mut store, &alice, "blue");
    join(&mut store, &bob, "blue");
    store
        .post(&alice, input("red", &[&bob_address]), 50, false)
        .unwrap();
    store.leave(&bob, "red", 60, false).unwrap();
    store.leave(&bob, "red", 61, false).unwrap();
    let red = store.history(Some(&alice), "red", 0, 10).unwrap();
    assert_eq!(red.total, 2);
    assert_eq!(red.items[1].author, "system");
    assert_eq!(red.items[1].mentions, [alice_address]);
    assert_eq!(store.history(Some(&alice), "blue", 0, 10).unwrap().total, 0);
}

#[test]
fn paginated_snapshot_matches_full_snapshot_across_section_boundaries_and_conflicts() {
    let mut store = Store::open(Path::new(":memory:")).unwrap();
    let (alice, bob, carol) = (principal("alice"), principal("bob"), principal("carol"));
    let alice_addr = join(&mut store, &alice, "alpha");
    let bob_addr = join(&mut store, &bob, "alpha");
    let carol_addr = join(&mut store, &carol, "beta");
    join(&mut store, &alice, "beta");
    join(&mut store, &bob, "beta");
    store.leave(&bob, "beta", 10, false).unwrap();
    store.attached(&alice, 11).unwrap();
    store.attached(&bob, 12).unwrap();
    store.detached(&bob, 13).unwrap();
    store
        .post(&alice, input(&format!("@{bob_addr}"), &[]), 14, false)
        .unwrap();
    store.watch(&alice, &bob_addr, false, 15, false).unwrap();
    store.watch(&alice, &carol_addr, false, 16, false).unwrap();
    store.watch(&carol, &alice_addr, false, 17, false).unwrap();

    let full = store.snapshot().unwrap();
    assert_eq!(
        store.snapshot_page(None, Some(0)).unwrap_err().kind,
        Kind::Usage
    );

    for page_size in [1, 2, 3, 5, 7, 256] {
        let mut sessions = Vec::new();
        let mut rooms = Vec::new();
        let mut members = Vec::new();
        let mut watches = Vec::new();
        let mut cursor = None;
        let mut watermark = None;
        loop {
            let page = store
                .snapshot_page(cursor.as_ref(), Some(page_size))
                .unwrap();
            let count =
                page.sessions.len() + page.rooms.len() + page.members.len() + page.watches.len();
            assert!((1..=page_size).contains(&count));
            if let Some(expected) = watermark {
                assert_eq!(page.watermark, expected);
            } else {
                watermark = Some(page.watermark);
            }
            sessions.extend(page.sessions);
            rooms.extend(page.rooms);
            members.extend(page.members);
            watches.extend(page.watches);
            cursor = page.next;
            if cursor.is_none() {
                break;
            }
        }
        assert_eq!(serde_json::json!(watermark.unwrap()), full["watermark"]);
        assert_eq!(serde_json::Value::Array(sessions), full["sessions"]);
        assert_eq!(serde_json::Value::Array(rooms), full["rooms"]);
        assert_eq!(serde_json::Value::Array(members), full["members"]);
        assert_eq!(serde_json::Value::Array(watches), full["watches"]);
    }

    let first = store.snapshot_page(None, Some(2)).unwrap();
    let token = first.next.expect("first page must continue");
    store
        .post(&alice, input("alpha", &[&bob_addr]), 20, false)
        .unwrap();
    assert_eq!(
        store.snapshot_page(Some(&token), Some(2)).unwrap_err().kind,
        Kind::Conflict
    );

    let mut sessions_only = Store::open(Path::new(":memory:")).unwrap();
    sessions_only.attached(&alice, 1).unwrap();
    sessions_only.attached(&bob, 2).unwrap();
    let exact = sessions_only.snapshot_page(None, Some(2)).unwrap();
    assert_eq!(exact.sessions.len(), 2);
    assert!(exact.next.is_none());
}
