use super::{cleanup_rule_path, is_system_path};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy)]
enum Profiles {
    None,
    Chromium,
    Firefox,
}

impl Profiles {
    fn accepts(self, profile: &str) -> bool {
        match self {
            Self::None => false,
            Self::Chromium => {
                profile == "default"
                    || profile
                        .strip_prefix("profile ")
                        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
            }
            Self::Firefox => profile.split_once('.').is_some_and(|(id, name)| {
                id.len() == 8
                    && id.bytes().all(|b| b.is_ascii_alphanumeric())
                    && matches!(name, "default" | "default-release" | "default-esr")
            }),
        }
    }
}

const RENDER: &[&str] = &[
    "Code Cache",
    "GPUCache",
    "DawnCache",
    "DawnGraphiteCache",
    "DawnWebGPUCache",
];
const WEB: &[&str] = &[
    "Cache",
    "Code Cache",
    "GPUCache",
    "DawnCache",
    "DawnGraphiteCache",
    "DawnWebGPUCache",
];
const SHADERS: &[&str] = &["GraphiteDawnCache", "GrShaderCache", "ShaderCache"];

// Share the same allowlist between direct discovery and full-scan classification.
// Keep messaging data, downloads, offline storage and profile roots out of scope.
struct Rule {
    folder: &'static str,
    profiles: Profiles,
    leaves: &'static [&'static str],
    app: &'static str,
}

const fn browser(folder: &'static str, app: &'static str) -> Rule {
    Rule {
        folder,
        profiles: Profiles::Chromium,
        leaves: WEB,
        app,
    }
}

const fn app(folder: &'static str, leaves: &'static [&'static str], app: &'static str) -> Rule {
    Rule {
        folder,
        profiles: Profiles::None,
        leaves,
        app,
    }
}

const LOCAL: &[Rule] = &[
    browser(r"Google\Chrome\User Data", "Google Chrome"),
    app(r"Google\Chrome\User Data", SHADERS, "Google Chrome"),
    browser(r"Google\Chrome SxS\User Data", "Chrome Canary"),
    app(r"Google\Chrome SxS\User Data", SHADERS, "Chrome Canary"),
    browser(r"Microsoft\Edge\User Data", "Microsoft Edge"),
    app(r"Microsoft\Edge\User Data", SHADERS, "Microsoft Edge"),
    browser(r"BraveSoftware\Brave-Browser\User Data", "Brave"),
    browser(r"Vivaldi\User Data", "Vivaldi"),
    browser(r"Chromium\User Data", "Chromium"),
    Rule {
        folder: r"Mozilla\Firefox\Profiles",
        profiles: Profiles::Firefox,
        leaves: &["cache2"],
        app: "Mozilla Firefox",
    },
];

const ROAMING: &[Rule] = &[
    app("Code", WEB, "Visual Studio Code"),
    app("Code - Insiders", WEB, "Visual Studio Code Insiders"),
    app("Cursor", RENDER, "Cursor"),
    app("GitHub Desktop", RENDER, "GitHub Desktop"),
    app("Trae", RENDER, "Trae"),
    app("douyin", RENDER, "Douyin"),
    app("QQ", RENDER, "QQ"),
    app(r"Tencent\WeChat\xweb\web", RENDER, "WeChat"),
    app(r"Tencent\WeChat\xweb\web_ng", RENDER, "WeChat"),
    app(r"Tencent\WeChat\xweb\miniprogram", RENDER, "WeChat"),
];

// Downloaded archives and local build outputs can be recreated, but an
// offline build may need them. Never auto-select these or their parent folders.
const DEV_LOCAL: &[Rule] = &[app("npm-cache", &["_cacache"], "npm")];
const DEV_PROFILE: &[Rule] = &[
    app(r".cargo\registry", &["cache"], "Cargo"),
    app(r".gradle\caches", &["build-cache-1"], "Gradle"),
];
const GROUPS: &[(&str, &[Rule])] = &[("LOCALAPPDATA", LOCAL), ("APPDATA", ROAMING)];
const REVIEW_ONLY: &[(&str, &[Rule])] =
    &[("LOCALAPPDATA", DEV_LOCAL), ("USERPROFILE", DEV_PROFILE)];

pub(super) fn is_app_cache_name(name: &str) -> bool {
    ["cache2", "_cacache", "build-cache-1"]
        .iter()
        .any(|leaf| name.eq_ignore_ascii_case(leaf))
        || WEB
            .iter()
            .chain(SHADERS)
            .any(|leaf| name.eq_ignore_ascii_case(leaf))
}

pub(crate) fn known_cache_app(path: &str) -> Option<&'static str> {
    match_cache(path, GROUPS)
}

fn match_cache(path: &str, groups: &[(&str, &[Rule])]) -> Option<&'static str> {
    let lower = cleanup_rule_path(path);
    let path = lower
        .strip_prefix(r"\\?\")
        .unwrap_or(&lower)
        .trim_end_matches('\\');
    let (parent, leaf) = path.rsplit_once('\\')?;
    if !is_app_cache_name(leaf) || is_system_path(path) {
        return None;
    }
    for &(variable, rules) in groups {
        let Ok(root) = std::env::var(variable) else {
            continue;
        };
        let root = cleanup_rule_path(&root);
        let root = root.trim_end_matches('\\');
        if root.as_bytes().get(1..3) != Some(b":\\") {
            continue;
        }
        let Some(relative) = parent.strip_prefix(root).and_then(|p| p.strip_prefix('\\')) else {
            continue;
        };
        for rule in rules {
            let matches = match rule.profiles {
                Profiles::None => relative.eq_ignore_ascii_case(rule.folder),
                profiles => relative.rsplit_once('\\').is_some_and(|(dir, name)| {
                    dir.eq_ignore_ascii_case(rule.folder) && profiles.accepts(name)
                }),
            };
            if matches && rule.leaves.iter().any(|n| n.eq_ignore_ascii_case(leaf)) {
                return Some(rule.app);
            }
        }
    }
    None
}

pub(crate) fn cache_label(path: &str) -> Option<&'static str> {
    known_cache_app(path).or_else(|| match_cache(path, REVIEW_ONLY))
}

fn plain_dir(path: &Path) -> bool {
    path.is_absolute()
        && path.ancestors().all(|p| {
            p.to_str()
                .is_some_and(|s| matches!(dirotter_platform::is_reparse_point(s), Ok(false)))
        })
        && path.is_dir()
}

fn discover(base: &Path, rules: &[Rule], out: &mut Vec<PathBuf>) {
    for rule in rules {
        let parent = base.join(rule.folder);
        if !plain_dir(&parent) {
            continue;
        }
        let mut collect = |dir: &Path| {
            for leaf in rule.leaves {
                let path = dir.join(leaf);
                if plain_dir(&path) {
                    out.push(path);
                }
            }
        };
        if matches!(rule.profiles, Profiles::None) {
            collect(&parent);
        } else if let Ok(entries) = std::fs::read_dir(&parent) {
            for entry in entries.flatten() {
                if entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| rule.profiles.accepts(&name.to_ascii_lowercase()))
                    && plain_dir(&entry.path())
                {
                    collect(&entry.path());
                }
            }
        }
    }
}

pub(crate) fn quick_cache_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for &(variable, rules) in GROUPS.iter().chain(REVIEW_ONLY) {
        if let Some(base) = std::env::var_os(variable) {
            discover(Path::new(&base), rules, &mut paths);
        }
    }
    paths.retain(|p| p.to_str().and_then(cache_label).is_some());
    paths.sort_unstable();
    paths.dedup();
    paths
}
#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use crate::cleanup::build_cleanup_analysis;
    use dirotter_core::{NodeKind, NodeStore, RiskLevel};
    use std::fs;

    #[test]
    fn cache_discovery_enumerates_only_supported_profile_leaves() {
        let root = std::env::temp_dir().join(format!("cache-discovery-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let valid = [
            r"Google\Chrome SxS\User Data\Default\DawnGraphiteCache",
            r"Google\Chrome\User Data\GrShaderCache",
            r"Microsoft\Edge\User Data\GraphiteDawnCache",
            r"Code - Insiders\Cache",
            r"Cursor\Code Cache",
            r"GitHub Desktop\GPUCache",
            r"Trae\DawnWebGPUCache",
            r"BraveSoftware\Brave-Browser\User Data\Profile 4\Cache",
            r"Mozilla\Firefox\Profiles\abcdefgh.default-release\cache2",
            r"Tencent\WeChat\xweb\web\GPUCache",
            r"QQ\Code Cache",
        ];
        let skip = [
            r"Google\Chrome\User Data\Profile 2\Local Storage",
            r"Google\Chrome\User Data\backup\DawnCache",
            r"Microsoft\Edge\User Data\Default\GraphiteDawnCache",
            r"Code - Insiders\User\Cache",
            r"Cursor\Cache",
            r"Trae\Cache",
            r"BraveSoftware\Brave-Browser\User Data\Profile backup\Cache",
            r"Mozilla\Firefox\Profiles\abcdefgh.default-release\storage",
            r"Tencent\WeChat\xweb\web\Cache",
            r"Tencent\WeChat\FileStorage\GPUCache",
            r"QQ\Cache",
            r"QQ\123456\Code Cache",
        ];
        for path in valid.into_iter().chain(skip) {
            fs::create_dir_all(root.join(path)).unwrap();
        }
        let mut actual = Vec::new();
        discover(&root, LOCAL, &mut actual);
        discover(&root, ROAMING, &mut actual);
        actual.sort_unstable();
        let mut expected = valid.map(|p| root.join(p));
        expected.sort_unstable();
        assert_eq!(actual, expected);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn chat_and_browser_labels_agree_with_automatic_selection() {
        let local = std::env::var("LOCALAPPDATA").unwrap();
        let roaming = std::env::var("APPDATA").unwrap();
        let mut store = NodeStore::default();
        let recognized = [
            (
                format!(r"{local}\Google\Chrome SxS\User Data\Default\DawnCache"),
                "Chrome Canary",
            ),
            (
                format!(r"{local}\Google\Chrome\User Data\GrShaderCache"),
                "Google Chrome",
            ),
            (
                format!(r"{local}\Microsoft\Edge\User Data\GraphiteDawnCache"),
                "Microsoft Edge",
            ),
            (
                format!(r"{roaming}\Code - Insiders\Cache"),
                "Visual Studio Code Insiders",
            ),
            (format!(r"{roaming}\Cursor\Code Cache"), "Cursor"),
            (
                format!(r"{roaming}\GitHub Desktop\GPUCache"),
                "GitHub Desktop",
            ),
            (format!(r"{roaming}\Trae\DawnWebGPUCache"), "Trae"),
            (
                format!(r"{local}\Mozilla\Firefox\Profiles\abcd1234.default\cache2"),
                "Mozilla Firefox",
            ),
            (
                format!(r"{local}\BraveSoftware\Brave-Browser\User Data\Default\Cache"),
                "Brave",
            ),
            (
                format!(r"{local}\Vivaldi\User Data\Profile 2\GPUCache"),
                "Vivaldi",
            ),
            (
                format!(r"{local}\Chromium\User Data\Default\Code Cache"),
                "Chromium",
            ),
            (
                format!(r"{roaming}\Tencent\WeChat\xweb\miniprogram\GPUCache"),
                "WeChat",
            ),
            (format!(r"{roaming}\QQ\Code Cache"), "QQ"),
        ];
        for (path, label) in &recognized {
            assert_eq!(cache_label(path), Some(*label));
            let name = path.rsplit('\\').next().unwrap().to_owned();
            store.add_node(None, name, path.clone(), NodeKind::Dir, 1);
        }
        for path in [
            format!(r"{local}\Mozilla\Firefox\Profiles\backup\cache2"),
            format!(r"{roaming}\Tencent\WeChat\xweb\web\Cache"),
            format!(r"{roaming}\QQ\Cache"),
            format!(r"{roaming}\QQ\User\Code Cache"),
            format!(r"{roaming}\Cursor\Cache"),
            format!(r"{roaming}\Trae\User\DawnWebGPUCache"),
            format!(r"{local}\Google\Chrome\User Data\Backup\DawnCache"),
            format!(r"{local}\Microsoft\Edge\User Data\Default\GrShaderCache"),
        ] {
            assert_eq!(cache_label(&path), None);
        }
        let analysis = build_cleanup_analysis(&store);
        assert_eq!(analysis.quick_clean_bytes, recognized.len() as u64);
        assert!(analysis
            .items
            .iter()
            .all(|item| item.risk == RiskLevel::Low));
    }

    #[test]
    fn developer_archives_and_build_outputs_are_review_only() {
        let profile = std::env::var("USERPROFILE").unwrap();
        let local = std::env::var("LOCALAPPDATA").unwrap();
        let mut store = NodeStore::default();
        for (path, app) in [
            (format!(r"{profile}\.cargo\registry\cache"), "Cargo"),
            (format!(r"{profile}\.gradle\caches\build-cache-1"), "Gradle"),
            (format!(r"{local}\npm-cache\_cacache"), "npm"),
        ] {
            assert_eq!(cache_label(&path), Some(app));
            assert_eq!(known_cache_app(&path), None);
            let name = path.rsplit('\\').next().unwrap().to_owned();
            let dir = store.add_node(None, name, path.clone(), NodeKind::Dir, 0);
            store.add_node(
                Some(dir),
                "x".into(),
                format!(r"{path}\x"),
                NodeKind::File,
                1024,
            );
        }
        for path in [
            format!(r"{profile}\.cargo\registry\src"),
            format!(r"{profile}\.cargo\credentials.toml"),
            format!(r"{profile}\.gradle\caches"),
            format!(r"{profile}\.gradle\gradle.properties"),
            format!(r"{local}\npm-cache\_npx"),
            format!(r"{local}\project\node_modules"),
            format!(r"{local}\project\_cacache"),
        ] {
            assert_eq!(cache_label(&path), None);
        }
        store.rollup();
        let analysis = build_cleanup_analysis(&store);
        assert_eq!(analysis.items.len(), 3);
        assert_eq!(analysis.reclaimable_bytes, 3072);
        assert_eq!(analysis.quick_clean_bytes, 0);
        assert!(analysis
            .items
            .iter()
            .all(|item| item.risk == RiskLevel::Medium));
    }

    #[test]
    fn developer_discovery_excludes_source_credentials_and_installs() {
        let root = std::env::temp_dir().join(format!("tools-discovery-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let valid = [
            r".cargo\registry\cache",
            r".gradle\caches\build-cache-1",
            r"npm-cache\_cacache",
        ];
        for path in valid.into_iter().chain([
            r".cargo\registry\src",
            r".cargo\bin",
            r".gradle\wrapper",
            r"npm-cache\_npx",
        ]) {
            fs::create_dir_all(root.join(path)).unwrap();
        }
        let mut actual = Vec::new();
        for (_, rules) in REVIEW_ONLY {
            discover(&root, rules, &mut actual);
        }
        actual.sort_unstable();
        assert_eq!(actual, valid.map(|p| root.join(p)));
        fs::remove_dir_all(root).unwrap();
    }
}
