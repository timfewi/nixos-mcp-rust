//! FlakeHub API source (Determinate Systems registry).

use reqwest::{Url, header::ACCEPT};
use serde_json::Value;

use crate::App;
use crate::config::FLAKEHUB_API;
use crate::http::{FetchError, Response};
use crate::text::{by_count, collapse, commas, ellipsize, json_text, parse_iso, str_of, strings, tally, truthy};
use crate::tool_error::{ToolError, ToolResult, err, error};

fn describe(failure: FetchError) -> ToolError {
    match failure {
        FetchError::Timeout => error("FlakeHub API timed out", "TIMEOUT"),
        FetchError::Parse(msg) => err(msg),
        other => error(format!("FlakeHub API error: {other}"), "API_ERROR"),
    }
}

async fn fetch(app: &App, url: &str, query: &[(&str, &str)]) -> Result<Response, FetchError> {
    app.http.send(app.http.get(url).query(query).header(ACCEPT, "application/json"), 15).await
}

/// Search FlakeHub flakes by name or description.
pub async fn search_flakehub(app: &App, query: &str, limit: i64) -> ToolResult {
    let url = format!("{FLAKEHUB_API}/search");
    let flakes = fetch(app, &url, &[("q", query)]).await.and_then(|resp| resp.ok()?.json()).map_err(describe)?;
    let flakes = flakes.as_array().map_or(&[][..], Vec::as_slice);
    if flakes.is_empty() {
        return Ok(format!("No flakes found on FlakeHub matching '{query}'"));
    }
    let flakes = &flakes[..flakes.len().min(limit as usize)];
    let mut results = vec![format!("Found {} flakes on FlakeHub matching '{query}':\n", flakes.len())];
    for flake in flakes {
        let org = str_of(flake, "org");
        let project = str_of(flake, "project");
        results.push(format!("* {org}/{project}"));
        let desc = str_of(flake, "description");
        if !desc.is_empty() {
            results.push(format!("  {}", ellipsize(&collapse(desc), 200)));
        }
        let labels = strings(flake.get("labels"));
        if !labels.is_empty() {
            results.push(format!("  Labels: {}", labels[..labels.len().min(5)].join(", ")));
        }
        results.push(format!("  https://flakehub.com/flake/{org}/{project}"));
        results.push(String::new());
    }
    Ok(crate::text::strip(&results.join("\n")).to_owned())
}

fn version_url(name: &str) -> Result<Url, ToolError> {
    let invalid =
        || error("FlakeHub flake name must be in 'org/project' format (e.g., 'NixOS/nixpkgs')", "INVALID_FORMAT");
    let (org, project) = name.split_once('/').ok_or_else(invalid)?;
    let valid_segment = |segment: &str| {
        !matches!(segment, "" | "." | "..")
            && segment.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    };
    if !valid_segment(org) || !valid_segment(project) {
        return Err(invalid());
    }
    let mut url = Url::parse(FLAKEHUB_API).map_err(err)?;
    url.path_segments_mut()
        .map_err(|()| err("Invalid FlakeHub API base URL"))?
        .pop_if_empty()
        .extend(["version", org, project, "*"]);
    Ok(url)
}

/// Get detailed info for a FlakeHub flake (org/project format).
pub async fn info_flakehub(app: &App, name: &str) -> ToolResult {
    let url = version_url(name)?;
    let not_found = || error(format!("Flake '{name}' not found on FlakeHub"), "NOT_FOUND");
    let version = match fetch(app, url.as_str(), &[]).await.and_then(|resp| resp.ok()?.json()) {
        Ok(version) => version,
        Err(FetchError::Status(404, _)) => return Err(not_found()),
        Err(failure) => return Err(describe(failure)),
    };

    let first_of = |keys: [&str; 2]| keys.iter().map(|key| str_of(&version, key)).find(|text| !text.is_empty());
    let mut results = vec![format!("FlakeHub Flake: {name}")];
    let mut push = |label: &str, value: &str| {
        if !value.is_empty() {
            results.push(format!("{label}: {value}"));
        }
    };
    push("Description", str_of(&version, "description"));
    push("Latest Version", first_of(["simplified_version", "version"]).unwrap_or(""));
    push("Revision", str_of(&version, "revision"));
    if let Some(count) = version.get("commit_count").filter(|count| truthy(count)) {
        push("Commits", &count.as_i64().map_or_else(|| json_text(count), commas));
    }
    push("Visibility", str_of(&version, "visibility"));
    let published = str_of(&version, "published_at");
    if let Some(published) = published
        .parse::<jiff::Timestamp>()
        .ok()
        .map(|ts| jiff::tz::TimeZone::UTC.to_datetime(ts))
        .or_else(|| parse_iso(published))
    {
        push("Published", &published.strftime("%Y-%m-%d %H:%M UTC").to_string());
    }
    if version.get("mirrored").is_some_and(truthy) {
        push("Source", "Mirrored from GitHub");
    }
    push("Download", first_of(["pretty_download_url", "download_url"]).unwrap_or(""));
    results.push(format!("FlakeHub URL: https://flakehub.com/flake/{name}"));
    Ok(results.join("\n"))
}

/// Get FlakeHub statistics.
pub async fn stats_flakehub(app: &App) -> ToolResult {
    let url = format!("{FLAKEHUB_API}/flakes");
    let flakes = fetch(app, &url, &[]).await.and_then(|resp| resp.ok()?.json()).map_err(describe)?;
    let flakes = flakes.as_array().map_or(&[][..], Vec::as_slice);
    let orgs = tally(flakes.iter().map(|flake| match flake.get("org") {
        Some(Value::String(org)) => org.as_str(),
        _ => "unknown",
    }));
    let all_labels: Vec<String> = flakes.iter().flat_map(|flake| strings(flake.get("labels"))).collect();
    let labels = tally(all_labels.iter().map(String::as_str));

    let mut results = vec![
        "FlakeHub Statistics:".to_owned(),
        format!("* Total flakes: {}", commas(flakes.len() as i64)),
        format!("* Organizations: {}", commas(orgs.len() as i64)),
        "* Top organizations:".to_owned(),
    ];
    for (org, count) in by_count(orgs).into_iter().take(5) {
        results.push(format!("  - {org}: {} flakes", commas(count)));
    }
    if !labels.is_empty() {
        results.push("* Top labels:".to_owned());
        for (label, count) in by_count(labels).into_iter().take(5) {
            results.push(format!("  - {label}: {} flakes", commas(count)));
        }
    }
    results.push("\nFlakeHub URL: https://flakehub.com/".to_owned());
    Ok(results.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::version_url;
    use crate::tool_error::ToolError;

    #[test]
    fn version_endpoint_requires_two_name_segments() -> Result<(), ToolError> {
        let url = version_url("NixOS/nixpkgs-foo.bar")?;
        assert_eq!(url.path(), "/version/NixOS/nixpkgs-foo.bar/*");
        assert_eq!(url.query(), None);
        for name in ["unknown", "/foo", "org/", "org/group/project", "org/.", "org/foo bar", "org/foo?bar"] {
            assert!(version_url(name).is_err(), "accepted {name:?}");
        }
        Ok(())
    }
}
