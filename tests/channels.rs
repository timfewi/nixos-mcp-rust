//! Channel discovery, resolution and failure handling.

mod common;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use common::*;
use mcp_nixos::config::{FALLBACK_STABLE_ALIAS, FALLBACK_UNSTABLE_ALIAS, FLAKE_INDEX};
use serde_json::json;
use tokio::sync::Notify;

fn aliases(names: &[&str]) -> Reply {
    json_reply(names.iter().map(|name| json!({"alias": name})).collect())
}

#[tokio::test]
async fn resolves_highest_generation_and_newest_release() {
    let fixture = serve(|request| search_backend(request).unwrap_or_else(|| status(404)));
    let app = fixture.app();
    let channels = app.caches.channels.resolved(&app.http).await;
    assert_eq!(channels["unstable"], "latest-50-nixos-unstable");
    assert_eq!(channels["stable"], "latest-50-nixos-26.05");
    assert_eq!(channels["beta"], "latest-50-nixos-26.05");
    assert_eq!(channels["25.11"], "latest-48-nixos-25.11");
    assert_eq!(channels.keys().next().map(String::as_str), Some("unstable"));
}

#[tokio::test]
async fn only_the_final_release_tag_promotes_beta_to_stable() {
    for (tag, stable) in [
        (status(404), "latest-53-nixos-26.11"),
        (status(503), "latest-53-nixos-26.11"),
        (json_reply(json!({"ref": "refs/tags/27.05-beta"})), "latest-53-nixos-26.11"),
        (json_reply(json!({"ref": "refs/tags/27.05"})), "latest-54-nixos-27.05"),
    ] {
        let fixture = serve(move |request| {
            if request.path.contains("_cat/aliases") {
                aliases(&["latest-53-nixos-26.11", "latest-54-nixos-27.05"])
            } else if request.path.ends_with("/git/ref/tags/27.05") {
                Reply { status: tag.status, body: tag.body.clone(), delay: tag.delay }
            } else {
                search_backend(request).unwrap_or_else(|| status(404))
            }
        });
        let app = fixture.app();
        let channels = app.caches.channels.resolved(&app.http).await;
        assert_eq!(channels["stable"], stable);
        assert_eq!(channels["beta"], "latest-54-nixos-27.05");
        assert_eq!(channels["27.05"], "latest-54-nixos-27.05");
        assert_eq!(fixture.count("/git/ref/tags/"), 1);
    }
}

#[tokio::test]
async fn concurrent_resolution_only_counts_winning_aliases_once() {
    let fixture = serve(|request| search_backend(request).unwrap_or_else(|| status(404)));
    let app = fixture.app();
    let resolve = || app.caches.channels.resolved(&app.http);
    let (a, b) = tokio::join!(resolve(), resolve());
    assert_eq!(a, b);
    assert_eq!(a, resolve().await);
    assert_eq!(fixture.count("_cat/aliases"), 1);
    assert_eq!(fixture.count("/_count"), 3);
    assert_eq!(fixture.count("latest-48-nixos-unstable"), 0);
}

#[tokio::test]
async fn confirmed_empty_alias_is_never_resolved() {
    let fixture = serve(|request| {
        if request.path.contains("_cat/aliases") {
            aliases(&["latest-50-nixos-unstable", "latest-51-nixos-unstable"])
        } else if request.path.contains("latest-51") {
            json_reply(json!({"count": 0}))
        } else {
            json_reply(json!({"count": 5}))
        }
    });
    let app = fixture.app();
    assert_eq!(app.caches.channels.resolved(&app.http).await["unstable"], "latest-50-nixos-unstable");
    assert_eq!(fixture.count("latest-51-nixos-unstable/_count"), 1);
    assert_eq!(fixture.count("latest-50-nixos-unstable/_count"), 1);
}

#[tokio::test]
async fn failed_count_is_cached_without_suppressing_the_alias() {
    let fixture = serve(|request| {
        if request.path.contains("_cat/aliases") {
            aliases(&["latest-48-nixos-unstable", "latest-50-nixos-unstable", "latest-50-nixos-26.05"])
        } else if request.path.contains("latest-50-nixos-unstable/_count") {
            status(503)
        } else {
            search_backend(request).unwrap_or_else(|| status(404))
        }
    });
    let app = fixture.app();
    let first = app.caches.channels.resolved(&app.http).await;
    assert_eq!(first["unstable"], "latest-50-nixos-unstable");
    assert_eq!(first["stable"], "latest-50-nixos-26.05");
    assert_eq!(app.caches.channels.resolved(&app.http).await, first);
    let listing = call(&app, json!({"action": "channels"})).await;
    assert!(listing.contains("Status: Unknown (document count unavailable)"), "{listing}");
    assert_eq!(fixture.count("_count"), 2);
    assert_eq!(fixture.count("_cat/aliases"), 1);
}

#[tokio::test]
async fn failed_discovery_uses_fallback_and_backs_off() {
    let healthy = Arc::new(AtomicBool::new(false));
    let flag = healthy.clone();
    let fixture = serve(move |request| {
        if flag.load(Ordering::SeqCst) { search_backend(request).unwrap_or_else(|| status(404)) } else { status(500) }
    });
    let app = fixture.app();
    let channels = &app.caches.channels;
    let fallback = channels.resolved(&app.http).await;
    assert_eq!(fallback["unstable"], FALLBACK_UNSTABLE_ALIAS);
    assert_eq!(fallback["stable"], FALLBACK_STABLE_ALIAS);
    assert_eq!(fallback["26.11"], "latest-53-nixos-26.11");
    let listing = call(&app, json!({"action": "channels"})).await;
    assert!(listing.starts_with("WARNING: Using fallback channels"), "{listing}");
    channels.resolved(&app.http).await;
    assert_eq!(fixture.count("_cat/aliases"), 1, "cooldown must stop a retry storm");

    healthy.store(true, Ordering::SeqCst);
    let flake_index = channels.flake_index(&app.http).await;
    assert_eq!(flake_index, FLAKE_INDEX, "the cooldown also covers the flake alias");
}

#[tokio::test]
async fn flake_index_comes_from_the_alias_probe() {
    let fixture = serve(|request| search_backend(request).unwrap_or_else(|| status(404)));
    let app = fixture.app();
    assert_eq!(app.caches.channels.flake_index(&app.http).await, "latest-51-group-manual");
}

#[tokio::test]
async fn flake_alias_lookup_does_not_wait_for_channel_counts() {
    let counting = Arc::new(Notify::new());
    let started = counting.clone();
    let fixture = serve(move |request| {
        if request.path.contains("_cat/aliases") {
            return aliases(&["latest-50-nixos-unstable", "latest-51-group-manual"]);
        }
        started.notify_one();
        let mut reply = json_reply(json!({"count": 42}));
        reply.delay = Duration::from_millis(1500);
        reply
    });
    let app = fixture.app();
    let channels = &app.caches.channels;
    let flakes = async {
        counting.notified().await;
        tokio::time::timeout(Duration::from_secs(1), channels.flake_index(&app.http)).await.ok()
    };
    let (_, flake_index) = tokio::join!(channels.resolved(&app.http), flakes);
    assert_eq!(flake_index.as_deref(), Some("latest-51-group-manual"));
    assert_eq!(fixture.count("_cat/aliases"), 1);
}

#[tokio::test]
async fn channel_listing_labels_indexed_commits_and_branch_heads() {
    let fixture = serve(move |request| {
        if request.path.contains("_cat/aliases") {
            return json_reply(json!([
                {"alias": "latest-50-nixos-unstable", "index": format!("nixos-50-unstable-{}", "a".repeat(40))},
                {"alias": "latest-50-nixos-26.05", "index": "nixos-50-26.05-latest"},
                {"alias": "latest-48-nixos-25.11", "index": format!("nixos-48-25.11-{}", "b".repeat(40))},
            ]));
        }
        if request.path.contains("api.github.com") {
            return json_reply(json!({"sha": "c".repeat(40)}));
        }
        search_backend(request).unwrap_or_else(|| status(404))
    });
    let app = fixture.app();
    let text = call(&app, json!({"action": "channels"})).await;
    assert!(text.starts_with("NixOS Channels:"), "{text}");
    assert!(text.contains("* stable (current: 26.05) -> latest-50-nixos-26.05"), "{text}");
    assert!(text.contains("Status: Available (1,234 documents)"), "{text}");
    assert!(text.contains("Branch: nixos-unstable"), "{text}");
    assert!(text.contains(&format!("Revision (indexed): {}", "a".repeat(40))));
    assert!(text.contains(&format!("Revision (indexed): {}", "b".repeat(40))));
    assert!(text.contains(&format!("Branch HEAD: {} (upstream; may be ahead of indexed data)", "c".repeat(40))));

    call(&app, json!({"action": "channels"})).await;
    assert_eq!(fixture.count("commits/nixos-unstable"), 0, "the alias target contains the indexed revision");
    assert_eq!(fixture.count("commits/nixos-26.05"), 1, "the TTL cache must answer repeat listings");
}

#[tokio::test]
async fn branch_head_lookups_run_concurrently_and_deduplicate_aliases() {
    let entered = Arc::new((Mutex::new(0), Condvar::new()));
    let fixture = serve(move |request| {
        if request.path.contains("_cat/aliases") {
            return aliases(&["latest-50-nixos-unstable", "latest-50-nixos-26.05"]);
        }
        if request.path.contains("/commits/") {
            let (requests, arrived) = &*entered;
            let Ok(mut requests) = requests.lock() else { return status(500) };
            *requests += 1;
            arrived.notify_all();
            let concurrent = arrived
                .wait_timeout_while(requests, Duration::from_secs(2), |count| *count == 1)
                .is_ok_and(|(count, _)| *count == 2);
            return if concurrent { json_reply(json!({"sha": "a".repeat(40)})) } else { status(503) };
        }
        search_backend(request).unwrap_or_else(|| status(404))
    });
    let text = call(&fixture.app(), json!({"action": "channels"})).await;
    assert_eq!(text.matches("Branch HEAD:").count(), 4, "{text}");
    assert_eq!(fixture.count("/commits/"), 2);
}

#[tokio::test]
async fn retired_nixos_alias_is_rediscovered_and_retried() {
    for args in [
        json!({"action": "search", "query": "hello"}),
        json!({"action": "info", "query": "hello"}),
        json!({"action": "info", "query": "services.hello.enable", "type": "option"}),
        json!({"action": "stats"}),
    ] {
        let retired = Arc::new(AtomicBool::new(false));
        let flag = retired.clone();
        let fixture = serve(move |request| {
            if request.path.contains("_cat/aliases") {
                return aliases(&[if flag.load(Ordering::SeqCst) {
                    "latest-51-nixos-unstable"
                } else {
                    "latest-50-nixos-unstable"
                }]);
            }
            if request.path.contains("latest-50") && flag.load(Ordering::SeqCst) {
                return status(404);
            }
            if request.path.ends_with("/_count") {
                return json_reply(json!({"count": 5}));
            }
            es_hits(vec![json!({
                "package_pname": "hello",
                "package_pversion": "2.0",
                "option_name": "services.hello.enable",
            })])
        });
        let app = fixture.app();
        let expected = call(&app, args.clone()).await;
        assert!(!expected.starts_with("Error"), "{expected}");
        retired.store(true, Ordering::SeqCst);
        assert_eq!(call(&app, args).await, expected);
        assert_eq!(fixture.count("_cat/aliases"), 2);
    }
}

#[tokio::test]
async fn retired_flake_alias_is_rediscovered_and_retried() {
    let retired = Arc::new(AtomicBool::new(false));
    let flag = retired.clone();
    let fixture = serve(move |request| {
        if request.path.contains("_cat/aliases") {
            return aliases(&[if flag.load(Ordering::SeqCst) {
                "latest-52-group-manual"
            } else {
                "latest-51-group-manual"
            }]);
        }
        if request.path.contains("latest-51") && flag.load(Ordering::SeqCst) {
            return status(404);
        }
        json_reply(json!({"count": 42}))
    });
    let app = fixture.app();
    let args = json!({"action": "stats", "source": "flakes"});
    let expected = "NixOS Flakes Statistics:\n* Available packages: 42";
    assert_eq!(call(&app, args.clone()).await, expected);
    retired.store(true, Ordering::SeqCst);
    assert_eq!(call(&app, args).await, expected);
    assert_eq!(fixture.count("_cat/aliases"), 2);
}

#[tokio::test]
async fn invalid_channels_get_suggestions() {
    let fixture = serve(|request| search_backend(request).unwrap_or_else(|| status(404)));
    let app = fixture.app();
    let text = call(&app, json!({"action": "search", "query": "x", "channel": "unstabl"})).await;
    assert_eq!(text, "Error (ERROR): Invalid channel 'unstabl'. Available channels: unstable");
    let text = call(&app, json!({"action": "stats", "channel": "nope"})).await;
    assert_eq!(text, "Error (ERROR): Invalid channel 'nope'. Available channels: unstable, stable, beta, 26.05, 25.11");
}
