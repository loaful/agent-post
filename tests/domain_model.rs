//! Bounded exploration of issued attention and membership transitions.

use agent_post::kernel::{Position, accept_position, in_attention};
use std::collections::{HashSet, VecDeque};

const SESSIONS: usize = 3;
const ROOMS: usize = 2;
const POSTS: usize = 4;
const STEPS: usize = 8;

// Each post template distinguishes its room, author and recipient. The two
// first posts in the same revision distinguish ordinal advancement from rev.
const LOG: [(usize, usize, usize); POSTS] = [(0, 0, 1), (1, 0, 1), (0, 1, 2), (1, 2, 0)];

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct World {
    count: usize,
    joined_after: [[Option<usize>; SESSIONS]; ROOMS],
    accepted: [usize; SESSIONS],
    issued: [[Option<(usize, usize)>; 2]; SESSIONS],
    watching: bool,
    detached: Option<bool>,
    notices: [u8; ROOMS],
}

#[derive(Clone, Copy, Debug)]
enum Command {
    Commit,
    Peek(usize),
    Accept(usize, usize),
    Leave(usize, usize),
    Rejoin(usize, usize),
    Watch,
    Attach,
    Detach,
    Grace,
}

fn position(index: usize) -> Position {
    if index == 0 {
        return Position::default();
    }
    Position {
        rev: index.div_ceil(2) as i64,
        ordinal: ((index - 1) % 2 + 1) as i64,
    }
}

impl World {
    fn start() -> Self {
        Self {
            count: 0,
            joined_after: [[Some(0); SESSIONS]; ROOMS],
            accepted: [0; SESSIONS],
            issued: [[None; 2]; SESSIONS],
            watching: false,
            detached: None,
            notices: [0; ROOMS],
        }
    }

    fn eligible(self, who: usize, index: usize) -> bool {
        let (room, _, recipient) = LOG[index - 1];
        recipient == who && self.joined_after[room][who].is_some_and(|join| join < index)
    }

    fn next_unread(self, who: usize) -> Option<usize> {
        (self.accepted[who] + 1..=self.count).find(|&index| self.eligible(who, index))
    }

    fn notice_recipients(self, room: usize) -> [bool; SESSIONS] {
        std::array::from_fn(|author| {
            self.joined_after[room][author].is_some()
                && (author == 2 && self.watching
                    || (1..=self.count).any(|index| {
                        let (post_room, sender, _) = LOG[index - 1];
                        post_room == room
                            && sender == author
                            && self.eligible(1, index)
                            && in_attention(
                                position(index).rev,
                                position(self.accepted[1]),
                                position(index),
                            )
                    }))
        })
    }

    fn step(mut self, command: Command, skip: bool) -> Option<Self> {
        match command {
            Command::Commit if self.count < POSTS => {
                let (room, author, recipient) = LOG[self.count];
                self.joined_after[room][author]?;
                self.joined_after[room][recipient]?;
                self.count += 1;
            }
            Command::Peek(who) => {
                self.issued[who][1] = self.issued[who][0];
                self.issued[who][0] = Some((self.accepted[who], self.next_unread(who)?));
            }
            Command::Accept(who, slot) => {
                let (lower, upper) = self.issued[who][slot]?;
                let end = if skip { self.count } else { upper };
                let new =
                    accept_position(position(self.accepted[who]), position(lower), position(end))
                        .ok()?;
                self.accepted[who] = (0..=self.count).find(|&item| position(item) == new)?;
            }
            Command::Leave(who, room) => {
                self.joined_after[room][who]?;
                if who == 1 {
                    self.notices[room] += 1;
                }
                self.joined_after[room][who] = None;
            }
            Command::Rejoin(who, room) if self.joined_after[room][who].is_none() => {
                self.joined_after[room][who] = Some(self.count);
            }
            Command::Watch
                if (0..ROOMS).any(|room| {
                    self.joined_after[room][1].is_some() && self.joined_after[room][2].is_some()
                }) =>
            {
                self.watching = true
            }
            Command::Attach => self.detached = None,
            Command::Detach if self.detached.is_none() => self.detached = Some(false),
            Command::Grace if self.detached == Some(false) => {
                for room in 0..ROOMS {
                    self.notices[room] += u8::from(self.joined_after[room][1].is_some());
                }
                self.detached = Some(true);
            }
            _ => return None,
        }
        Some(self)
    }
}

fn explore(skip: bool) -> Result<usize, Vec<Command>> {
    let mut operations = vec![
        Command::Commit,
        Command::Watch,
        Command::Attach,
        Command::Detach,
        Command::Grace,
    ];
    for who in 0..SESSIONS {
        operations.extend([
            Command::Peek(who),
            Command::Accept(who, 0),
            Command::Accept(who, 1),
        ]);
        for room in 0..ROOMS {
            operations.extend([Command::Leave(who, room), Command::Rejoin(who, room)]);
        }
    }
    let first = World::start();
    let mut seen = HashSet::from([first]);
    let mut queue = VecDeque::from([(first, Vec::new())]);
    while let Some((world, path)) = queue.pop_front() {
        if path.len() == STEPS {
            continue;
        }
        for &cmd in &operations {
            let Some(next) = world.step(cmd, skip) else {
                continue;
            };
            let mut path = path.clone();
            path.push(cmd);
            if let Command::Accept(who, slot) = cmd {
                let (_, issued_upper) = world.issued[who][slot].unwrap();
                if next.accepted[who] != world.accepted[who].max(issued_upper) {
                    return Err(path);
                }
            }
            for room in 0..ROOMS {
                let expected = match cmd {
                    Command::Leave(1, left) => left == room,
                    Command::Grace => world.joined_after[room][1].is_some(),
                    _ => false,
                };
                assert_eq!(
                    next.notices[room] - world.notices[room],
                    u8::from(expected),
                    "{path:?}"
                );
                let recipients = world.notice_recipients(room);
                assert!(!recipients[1], "{path:?}");
                for (who, included) in recipients.into_iter().enumerate() {
                    assert!(
                        !included || world.joined_after[room][who].is_some(),
                        "{path:?}"
                    );
                }
            }
            if seen.insert(next) {
                queue.push_back((next, path));
            }
        }
    }
    Ok(seen.len())
}

#[test]
fn explores_three_sessions_two_rooms_four_posts() {
    let explored = explore(false).expect("valid attention replays");
    assert!(explored > 10_000, "explored only {explored} states");
    eprintln!("attention model: {explored} states, {STEPS} steps");
}

#[test]
fn negative_control_rejects_skip_ahead() {
    let path = explore(true).expect_err("skipping unissued posts must be detected");
    assert!(matches!(path.last(), Some(Command::Accept(_, _))));
    eprintln!("skip-ahead witness: {path:?}");
}
