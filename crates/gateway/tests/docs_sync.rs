//! gh#104: docs-sync guards — the quickstart dependency must match the
//! published crate, the README crate map must cover all 12 crates, and
//! FastEmbed must stay qualified as deferred until it is restored.

const QUICKSTART: &str = include_str!("../../../docs/llms/quickstart.md");
const README: &str = include_str!("../../../README.md");
const SITE_DATA: &str = include_str!("../../../site/src/lib/data.ts");

/// The workspace version, read from `crates/gateway/Cargo.toml` (every crate
/// shares the release version — `site/package.json` reads the same value)
/// so the test tracks the real release instead of repeating the number.
fn workspace_version() -> String {
    let manifest = include_str!("../Cargo.toml");
    manifest
        .lines()
        .find(|l| l.trim_start().starts_with("version ="))
        .expect("workspace version in crates/gateway/Cargo.toml")
        .split('"')
        .nth(1)
        .expect("version value")
        .to_string()
}

#[test]
fn quickstart_dependency_matches_the_published_crate() {
    let version = workspace_version();
    // Package rename: the crate is `sensei-gateway`, the import is `gateway`.
    assert!(
        QUICKSTART.contains("package = \"sensei-gateway\""),
        "quickstart must name the package rename so the import resolves"
    );
    assert!(
        QUICKSTART.contains(&format!("tag = \"v{version}\"")),
        "quickstart tag must match v{version}"
    );
    assert!(
        !QUICKSTART.contains("v0.3.0") && !QUICKSTART.contains("local-fastembed"),
        "quickstart must not reference the stale v0.3.0 / local-fastembed feature"
    );
}

#[test]
fn readme_covers_all_crates() {
    for crate_name in [
        "sensei-kernel",
        "sensei-gateway",
        "sensei-cloud-providers",
        "sensei-local-providers",
        "sensei-local-engine",
        "sensei-orchestrator-core",
        "sensei-orchestrator",
        "sensei-orchestrator-store",
        "sensei-orchestrator-testkit",
        "sensei-vault",
        "sensei-kokoro",
        "decision-bench",
        "sensei-mcp-client",
        "sensei-eval-harness",
    ] {
        assert!(
            README.contains(crate_name),
            "README crate map must cover {crate_name}"
        );
    }
}

#[test]
fn fastembed_stays_qualified_as_deferred() {
    for doc in [README, SITE_DATA, QUICKSTART] {
        // No consumer snippet may enable the inert placeholder feature.
        assert!(
            !doc.contains("features = [\"local-fastembed\"]")
                && !doc.contains("features = [\"fastembed\"]"),
            "docs must not prescribe the deferred fastembed feature"
        );
    }
    assert!(
        README.contains("DEFERRED") && README.contains("inert placeholder"),
        "README must qualify FastEmbed as deferred/inert until restored"
    );
    assert!(
        SITE_DATA.contains("Fourteen crates"),
        "site crate list must report all twelve"
    );
}
