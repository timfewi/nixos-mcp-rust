//! NixOS options at a project's locked nixpkgs revision.
//!
//! The search index follows the channels. These lookups evaluate the option tree
//! of the pinned source, so they describe exactly what the project builds with.

use serde_json::Value;

use super::flake_inputs::{eval_pinned, pinned_call};
use crate::text::{collapse, commas, ellipsize, str_of, strings, strip};
use crate::tool_error::{ToolError, ToolResult, error};

const PINNED_OPTION: &str = include_str!("pinned_options.nix");

fn option_path(name: &str) -> Result<Vec<&str>, ToolError> {
    let name = strip(name).trim_end_matches('.');
    if name.is_empty() {
        return Ok(Vec::new());
    }
    let path: Vec<&str> = name.split('.').collect();
    if path.iter().any(|part| part.is_empty()) {
        return Err(error(
            "Expected an option path such as services.nginx.enable or services.nginx.virtualHosts.<name>.root",
            "INVALID_FORMAT",
        ));
    }
    Ok(path)
}

async fn eval(flake_dir: &str, input: &str, name: &str, system: &str) -> Result<(Value, Value), ToolError> {
    let path = option_path(name)?;
    let (data, locked) =
        eval_pinned(flake_dir, input, |locked| pinned_call(PINNED_OPTION, locked, &path, system)).await?;
    if data.is_null() {
        return Err(error(format!("Option '{name}' not found in pinned input '{input}'"), "NOT_FOUND"));
    }
    Ok((data, locked))
}

fn children(data: &Value) -> &[Value] {
    data.get("children").and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

/// One line naming the evaluated source, apart from the option's own fields.
fn pin(locked: &Value, input: &str) -> String {
    let (owner, repo) = (str_of(locked, "owner"), str_of(locked, "repo"));
    let source = match (owner.is_empty() || repo.is_empty(), str_of(locked, "url")) {
        (false, _) => format!("{owner}/{repo}"),
        (true, "") => str_of(locked, "path").to_owned(),
        (true, url) => url.to_owned(),
    };
    let revision = match str_of(locked, "rev") {
        "" => str_of(locked, "narHash"),
        revision => revision,
    };
    format!("Pinned input: {input} ({source} at {revision})")
}

fn format_option(data: &Value, locked: &Value, name: &str, input: &str) -> String {
    let mut lines = vec![format!("Option: {name}")];
    for (label, key) in
        [("Type", "type"), ("Description", "description"), ("Default", "default"), ("Example", "example")]
    {
        let value = strip(str_of(data, key));
        if !value.is_empty() {
            lines.push(format!("{label}: {value}"));
        }
    }
    if data.get("readOnly").and_then(Value::as_bool) == Some(true) {
        lines.push("Read-only: yes".to_owned());
    }
    lines.extend(strings(data.get("declarations")).iter().map(|file| format!("Declared in: {file}")));
    let nested: Vec<&str> = children(data).iter().map(|child| str_of(child, "name")).collect();
    if !nested.is_empty() {
        lines.push(format!("Nested options: {}", nested.join(", ")));
    }
    lines.push(pin(locked, input));
    lines.join("\n")
}

fn format_children(data: &Value, locked: &Value, prefix: &str, input: &str, limit: usize) -> String {
    let children = children(data);
    let place = if prefix.is_empty() { "at the top level".to_owned() } else { format!("under '{prefix}'") };
    let mut lines = vec![format!("Pinned NixOS options {place} ({} found):", commas(children.len() as i64))];
    lines.push(String::new());
    for child in children.iter().take(limit) {
        let name = str_of(child, "name");
        lines.push(match child.get("type").and_then(Value::as_str) {
            Some(kind) => format!("* {name}\n  Type: {}", ellipsize(&collapse(kind), 120)),
            None => format!("* {name}.*"),
        });
    }
    let remaining = children.len().saturating_sub(limit);
    if remaining > 0 {
        lines.push(format!("... and {} more", commas(remaining as i64)));
    }
    lines.push(String::new());
    lines.push(pin(locked, input));
    lines.join("\n")
}

/// Describe one option of the pinned nixpkgs input.
pub async fn info(flake_dir: &str, input: &str, name: &str, system: &str) -> ToolResult {
    let (data, locked) = eval(flake_dir, input, name, system).await?;
    if data.get("isOption").and_then(Value::as_bool) != Some(true) {
        return Err(error(
            format!("'{name}' is a group of options in pinned input '{input}'. Use action=browse to list it."),
            "NOT_FOUND",
        ));
    }
    Ok(format_option(&data, &locked, name, input))
}

/// List the options directly below a prefix, or the top level without one.
pub async fn browse(flake_dir: &str, input: &str, prefix: &str, system: &str, limit: usize) -> ToolResult {
    let prefix = strip(prefix).trim_end_matches('.');
    let (data, locked) = eval(flake_dir, input, prefix, system).await?;
    if children(&data).is_empty() {
        return Err(error(format!("'{prefix}' has no nested options. Use action=info with type=option."), "NOT_FOUND"));
    }
    Ok(format_children(&data, &locked, prefix, input, limit))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn option_paths_reject_empty_segments() {
        assert_eq!(option_path("services.nginx.").ok(), Some(vec!["services", "nginx"]));
        assert_eq!(option_path(" ").ok(), Some(vec![]));
        assert!(option_path("services..nginx").is_err());
    }

    #[test]
    fn options_name_their_pin_and_nested_options() {
        let data = json!({"isOption": true, "type": "boolean", "description": "Enable it.\n", "default": "false",
            "example": null, "readOnly": true, "declarations": ["nixos/modules/a.nix"],
            "children": [{"name": "root", "type": "path"}]});
        let locked = json!({"type": "github", "owner": "NixOS", "repo": "nixpkgs", "rev": "7"});
        assert_eq!(
            format_option(&data, &locked, "a.b", "nixpkgs"),
            "Option: a.b\nType: boolean\nDescription: Enable it.\nDefault: false\nRead-only: yes\n\
             Declared in: nixos/modules/a.nix\nNested options: root\n\
             Pinned input: nixpkgs (NixOS/nixpkgs at 7)"
        );
    }

    #[test]
    fn browsing_marks_groups_and_counts_the_rest() {
        let data =
            json!({"children": [{"name": "nginx", "type": null}, {"name": "x", "type": "boolean"}, {"name": "y"}]});
        let text =
            format_children(&data, &json!({"url": "https://x.dev/a", "narHash": "sha256-a"}), "services", "nixpkgs", 2);
        assert_eq!(
            text,
            "Pinned NixOS options under 'services' (3 found):\n\n* nginx.*\n* x\n  Type: boolean\n... and 1 more\n\n\
             Pinned input: nixpkgs (https://x.dev/a at sha256-a)"
        );
    }
}
