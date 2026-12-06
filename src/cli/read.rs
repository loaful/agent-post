use super::{
    Acceptance, Action,
    output::{self, Meta, Response},
    registry::Args,
};
use crate::{
    kernel::{Fault, Kind, Principal, Result},
    runtime::{Client, Paths},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

pub fn validate(args: &Args) -> Result<()> {
    let history = args.has("room");
    let ids = !args.positionals.is_empty();
    let cursor = args.get("cursor");
    let invalid_cursor = cursor.is_some_and(|cursor| {
        if history || ids {
            cursor.parse::<i64>().is_err()
        } else {
            cursor.len() != 86 || !(args.has("peek") || args.has("dry-run"))
        }
    });
    let fields_discard_body = args
        .get("fields")
        .is_some_and(|fields| !fields.split(',').any(|field| field == "body"));
    if !history && !ids && !(args.has("peek") || args.has("dry-run")) && fields_discard_body {
        return Err(Fault::usage(
            "Use --peek when projecting away post bodies, or include body in --fields before accepting attention.",
        ));
    }
    if history && ids
        || args.has("peek") && (history || ids)
        || args.has("after") && !history
        || args.has("after") && cursor.is_some()
        || invalid_cursor
    {
        return Err(Fault::usage(
            "Choose attention, room history (--room), or explicit post ids. Use --peek to page attention without accepting it.",
        ));
    }
    Ok(())
}

pub fn run(
    mut client: Client,
    paths: Paths,
    owner: Principal,
    args: &Args,
    meta: &mut Meta,
) -> Result<Action> {
    let limit = args.integer("limit");
    let cursor = args.get("cursor");
    let numeric_cursor = cursor.and_then(|value| value.parse::<i64>().ok());
    let peek = !args.has("room") && args.positionals.is_empty();
    let mut page = if let Some(room) = args.get("room") {
        client.call(
            "ap.history",
            json!({"room":room,"after":args.integer("after").or(numeric_cursor),"limit":limit}),
        )?
    } else if peek {
        client.call("ap.peek", json!({"limit":limit,"cursor":cursor}))?
    } else {
        client.call(
            "ap.get",
            json!({"ids":args.positionals,"offset":numeric_cursor,"limit":limit}),
        )?
    };
    let token = page
        .as_object_mut()
        .and_then(|map| map.remove("token"))
        .and_then(|value| value.as_str().map(str::to_owned));
    let limit_bytes = args.integer("limit-bytes").unwrap_or(16 * 1024) as usize;
    let preview = args.has("dry-run");
    let requested = args.get("fields").is_none_or(|fields| {
        fields
            .split(',')
            .any(|name| matches!(name, "body" | "truncated" | "full_path" | "total_bytes"))
    });
    let items = page
        .get_mut("items")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| Fault::new(Kind::Runtime, "The read result has no item list."))?;
    if requested {
        for item in items.iter_mut() {
            fence(&paths, item, limit_bytes, preview)?;
        }
    }
    let accept_token = token.filter(|_| !args.has("peek") && !preview);
    if peek {
        meta.unread = page["unread"].as_i64();
        if accept_token.is_some() {
            meta.expected_unread_after_accept = Some(
                page["total"].as_i64().unwrap_or(0).saturating_sub(
                    page["items"]
                        .as_array()
                        .map_or(0, |items| items.len() as i64),
                ),
            );
        }
        page["acceptance"] = json!(if accept_token.is_some() {
            "after_flush"
        } else {
            "skipped"
        });
        if !args.has("peek") && !preview && page["truncated"] == true {
            page["continue_command"] = json!("ap read");
        }
        if let Some(map) = page.as_object_mut() {
            map.remove("unread");
            if map.get("next_cursor").is_some_and(Value::is_null) {
                map.remove("next_cursor");
            }
        }
    }
    if preview {
        page["dry_run"] = json!(true);
    }
    output::project(&mut page, args.get("fields"));
    let human = human(&page);
    Ok(Action::Reply {
        response: Response {
            data: page,
            human: Some(human),
        },
        accept: accept_token.map(|token| {
            Box::new(Acceptance {
                client,
                paths,
                owner,
                token,
            })
        }),
    })
}

fn fence(paths: &Paths, item: &mut Value, limit: usize, preview: bool) -> Result<()> {
    let Some(body) = item.get("body").and_then(Value::as_str) else {
        return Ok(());
    };
    let size = body.len();
    let mut end = size.min(limit);
    while !body.is_char_boundary(end) {
        end -= 1;
    }
    let mut full = None;
    if end < size {
        let filename = format!("{:x}.txt", Sha256::digest(body.as_bytes()));
        if preview {
            full = Some(paths.home.join("cache/blobs").join(filename));
        } else {
            let dir = paths.private_subdir("cache/blobs")?;
            let path = dir.join(filename);
            output::atomic_file(&dir, &path, body.as_bytes())?;
            full = Some(path);
        }
    }
    let clean: String = body[..end]
        .chars()
        .filter(|&ch| {
            (!ch.is_control() || matches!(ch, '\t' | '\n'))
                && !matches!(ch,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}')
        })
        .collect();
    let longest = clean.split(|ch| ch != '`').map(str::len).max().unwrap_or(0);
    let boundary = "`".repeat(3.max(longest + 1));
    item["body"] = json!(format!("{boundary}text\n{clean}\n{boundary}"));
    if let Some(path) = full {
        item["truncated"] = json!(true);
        item["full_path"] = json!(path);
        item["total_bytes"] = json!(size);
    }
    Ok(())
}

fn human(page: &Value) -> String {
    let Some(items) = page["items"].as_array() else {
        return page.to_string();
    };
    if items.is_empty() {
        return "No posts.".into();
    }
    let mut text = String::new();
    for item in items {
        if let Some(id) = item["id"].as_str() {
            text.push_str(id);
            if let Some(author) = item["author"].as_str() {
                text.push_str(&format!("  {author}"));
            }
            if let Some(room) = item["room"].as_str() {
                text.push_str(&format!("  {room}"));
            }
            text.push('\n');
        }
        if let Some(body) = item["body"].as_str() {
            text.push_str(body);
            text.push('\n');
        }
        if let Some(path) = item["full_path"].as_str() {
            text.push_str(&format!("Full body: {path}\n"));
        }
        if item.get("targets").is_some() || item.get("id").is_none() && item.get("body").is_none() {
            let mut detail = item.clone();
            if let Some(object) = detail.as_object_mut() {
                for key in ["body", "id", "author", "room", "full_path"] {
                    object.remove(key);
                }
            }
            text.push_str(&format!("{detail}\n"));
        }
    }
    if let Some(cursor) = page.get("next_cursor") {
        text.push_str(&format!("Next cursor: {cursor}\n"));
    }
    text
}
