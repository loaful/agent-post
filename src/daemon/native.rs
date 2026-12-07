use super::Hub;
use crate::{
    kernel::{self, Fault, Kind, Principal, Result},
    store::{Page, PostInput},
    wire::{self, Peer, Role},
};
use serde::Deserialize;
use serde_json::{Value, json};

const DEFAULT_PAGE: i64 = 20;
const MAX_PAGE: i64 = 32;
const DEFAULT_SNAPSHOT_PAGE: i64 = 256;
const MAX_SNAPSHOT_PAGE: i64 = 256;

fn limit(value: Option<i64>) -> Result<i64> {
    let limit = value.unwrap_or(DEFAULT_PAGE);
    if !(1..=MAX_PAGE).contains(&limit) {
        return Err(Fault::usage("Set limit from 1 to 32."));
    }
    Ok(limit)
}

fn snapshot_limit(value: Option<i64>) -> Result<usize> {
    let limit = value.unwrap_or(DEFAULT_SNAPSHOT_PAGE);
    if !(1..=MAX_SNAPSHOT_PAGE).contains(&limit) {
        return Err(Fault::usage("Set limit from 1 to 256."));
    }
    Ok(limit as usize)
}

fn offset(value: Option<i64>) -> Result<i64> {
    let offset = value.unwrap_or_default();
    if offset < 0 {
        return Err(Fault::usage("Use a nonnegative cursor."));
    }
    Ok(offset)
}

fn caller(peer: &Peer) -> Result<&Principal> {
    if peer.role == Role::Cli
        && let Some(principal) = &peer.principal
    {
        return Ok(principal);
    }
    Err(Fault::new(
        Kind::PermissionDenied,
        "This method requires a CLI session bound in hello.",
    ))
}

fn viewer(peer: &Peer) -> Result<Option<&Principal>> {
    if peer.role == Role::Operator {
        Ok(None)
    } else {
        caller(peer).map(Some)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RoomMutation {
    room: String,
    #[serde(default)]
    dry_run: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Watch {
    target: String,
    #[serde(default)]
    off: bool,
    #[serde(default)]
    dry_run: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Who {
    room: Option<String>,
    limit: Option<i64>,
    offset: Option<i64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Peek {
    limit: Option<i64>,
    cursor: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Accept {
    token: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct History {
    room: String,
    limit: Option<i64>,
    after: Option<i64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Get {
    ids: Vec<String>,
    limit: Option<i64>,
    offset: Option<i64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Stop {
    #[serde(default)]
    dry_run: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    limit: Option<i64>,
    page_cursor: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

impl Hub {
    pub(super) fn native(&mut self, peer: &Peer, method: &str, mut args: Value) -> Result<Value> {
        if peer.role == Role::AgentMcp {
            return Err(Fault::new(
                Kind::PermissionDenied,
                "Native methods are unavailable on an agent MCP connection.",
            ));
        }
        let now = kernel::now();
        match method {
            "ap.join" | "ap.leave" => {
                let who = caller(peer)?;
                let request = wire::params::<RoomMutation>(args)?;
                let mut outcome = if method == "ap.join" {
                    self.store.join(who, &request.room, now, request.dry_run)?
                } else {
                    self.store.leave(who, &request.room, now, request.dry_run)?
                };
                if request.dry_run {
                    if method == "ap.join" {
                        outcome["address_provisional"] = json!(true);
                    }
                    outcome["dry_run"] = json!(true);
                }
                Ok(outcome)
            }
            "ap.watch" => {
                let who = caller(peer)?;
                let request = wire::params::<Watch>(args)?;
                let mut outcome =
                    self.store
                        .watch(who, &request.target, request.off, now, request.dry_run)?;
                if request.dry_run {
                    outcome["dry_run"] = json!(true);
                }
                Ok(outcome)
            }
            "ap.post" => {
                let who = caller(peer)?;
                let map = args
                    .as_object_mut()
                    .ok_or_else(|| Fault::usage("Supply a post parameters object."))?;
                let preview = map
                    .remove("dry_run")
                    .map(wire::params::<bool>)
                    .transpose()?
                    .unwrap_or_default();
                let id = map
                    .get("id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| Fault::usage("Supply a hyphenated post UUID."))?;
                kernel::post_id(id)?;
                if let Some(id) = map.get("reply_to").and_then(Value::as_str) {
                    kernel::post_id(id)?;
                }
                let request = wire::params::<PostInput>(args)?;
                let mut outcome = self.store.post(who, request, now, preview)?;
                if preview {
                    outcome["dry_run"] = json!(true);
                }
                Ok(outcome)
            }
            "ap.who" => {
                let who = viewer(peer)?;
                let request = wire::params::<Who>(args)?;
                let room = request.room.as_deref().map(kernel::room_ref).transpose()?;
                let page =
                    self.store
                        .who(who, room, offset(request.offset)?, limit(request.limit)?)?;
                Ok(serde_json::to_value(page)?)
            }
            "ap.peek" => {
                let who = caller(peer)?;
                let request = wire::params::<Peek>(args)?;
                let after = request
                    .cursor
                    .as_deref()
                    .map(|token| self.codec.page(who, token))
                    .transpose()?
                    .map(|(_, upper)| upper);
                let page = self.store.peek_after(who, limit(request.limit)?, after)?;
                let token = (!page.page.items.is_empty())
                    .then(|| self.codec.issue_page(who, page.lower, page.upper));
                let mut output = serde_json::to_value(page)?;
                output["unread"] = json!(self.store.unread(who)?);
                output["next_cursor"] = token
                    .as_ref()
                    .filter(|_| output["truncated"] == true)
                    .map_or(Value::Null, |token| json!(token));
                output["token"] = json!(token);
                Ok(output)
            }
            "ap.accept" => {
                let who = caller(peer)?;
                let request = wire::params::<Accept>(args)?;
                let (lower, upper) = self.codec.page(who, &request.token)?;
                self.store.accept_authenticated_page(who, lower, upper, now)
            }
            "ap.history" => {
                let who = viewer(peer)?;
                let request = wire::params::<History>(args)?;
                let room = kernel::room_ref(&request.room)?;
                let page =
                    self.store
                        .history(who, room, offset(request.after)?, limit(request.limit)?)?;
                Ok(serde_json::to_value(page)?)
            }
            "ap.get" => {
                let who = viewer(peer)?;
                let request = wire::params::<Get>(args)?;
                let ids = request
                    .ids
                    .iter()
                    .map(|id| kernel::post_id(id))
                    .collect::<Result<Vec<_>>>()?;
                let limit = limit(request.limit)? as usize;
                let offset = offset(request.offset)? as usize;
                let total = ids.len();
                if total == 0 {
                    return Err(Fault::usage("Supply at least one post id."));
                }
                let items = ids
                    .iter()
                    .skip(offset)
                    .take(limit)
                    .map(|id| self.store.get(who, &id.to_string()))
                    .collect::<Result<Vec<_>>>()?;
                let next = offset.saturating_add(items.len());
                Ok(serde_json::to_value(Page {
                    items,
                    total: total as i64,
                    truncated: next < total,
                    next_cursor: (next < total).then_some(next as i64),
                })?)
            }
            "ap.unread" => {
                wire::params::<Empty>(args)?;
                let unread = peer
                    .principal
                    .as_ref()
                    .map(|who| self.store.unread(who))
                    .transpose()?;
                Ok(json!({"unread":unread}))
            }
            "ap.status" => {
                wire::params::<Empty>(args)?;
                self.store.status(peer.principal.as_ref())
            }
            "ap.snapshot" if peer.role == Role::Operator => {
                let request = wire::params::<Snapshot>(args)?;
                let limit = match (request.limit, request.page_cursor.as_deref()) {
                    (Some(value), _) => Some(snapshot_limit(Some(value))?),
                    (None, Some(_)) => Some(snapshot_limit(None)?),
                    (None, None) => None,
                };
                let after = request
                    .page_cursor
                    .as_deref()
                    .map(|token| self.codec.snapshot_page(token))
                    .transpose()?;
                let page = self.store.snapshot_page(after.as_ref(), limit)?;
                let next_page_cursor = page
                    .next
                    .as_ref()
                    .map(|cursor| self.codec.issue_snapshot_page(cursor));
                let truncated = next_page_cursor.is_some();
                Ok(json!({
                    "watermark": page.watermark,
                    "sessions": page.sessions,
                    "rooms": page.rooms,
                    "members": page.members,
                    "watches": page.watches,
                    "cursor": self.codec.snapshot_cursor(page.watermark),
                    "truncated": truncated,
                    "next_page_cursor": next_page_cursor,
                }))
            }
            "ap.snapshot" => Err(Fault::new(
                Kind::PermissionDenied,
                "Only operators may read a complete snapshot.",
            )),
            "ap.stop" if peer.role == Role::Cli => {
                let request = wire::params::<Stop>(args)?;
                self.stopped = !request.dry_run;
                Ok(json!({"changed":true,"dry_run":request.dry_run}))
            }
            "ap.stop" => Err(Fault::new(
                Kind::PermissionDenied,
                "Only a local CLI call may stop the daemon.",
            )),
            _ => Err(Fault::new(Kind::Unsupported, "Method not found.")),
        }
    }
}
