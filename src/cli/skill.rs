use super::{
    output,
    registry::{COMMANDS, Verb},
};
use crate::{kernel::Result, runtime::Paths};
use serde_json::{Value, json};

const EMBEDDED: &str = include_str!("../../docs/cli/SKILL.md");
const MARKER: &str = "<!-- Registry table follows. -->";

fn generated() -> String {
    let mut entries = String::new();
    for command in COMMANDS
        .iter()
        .filter(|command| command.verb != Verb::Operator)
    {
        entries.push_str(&format!("- `ap {}`. {}\n", command.syntax, command.summary));
    }
    entries
}

pub fn render() -> String {
    let (preamble, _) = EMBEDDED.split_once(MARKER).expect("skill registry marker");
    format!("{preamble}{MARKER}\n{}", generated())
}

pub fn install(paths: &Paths, preview: bool) -> Result<Value> {
    let content = render();
    let dir = paths.home.join("skills/agent-post");
    let path = dir.join("SKILL.md");
    let existing = output::read_file_bounded(&path, 64 * 1024)?;
    let changed = existing.as_deref() != Some(content.as_bytes());
    if changed && !preview {
        let dir = paths.private_subdir("skills/agent-post")?;
        output::atomic_file(&dir, &path, content.as_bytes())?;
    }
    Ok(json!({"path":path,"changed":changed,"dry_run":preview}))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn embedded_skill_matches_all_registry_commands() {
        assert_eq!(
            EMBEDDED,
            render(),
            "Regenerate docs/cli/SKILL.md using ap skill -o json and its data.content field."
        );
    }
}
