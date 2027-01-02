//! The fork's own tests of the updater: where its updates come from, and how its tags read.
//! They have a file of their own so that a merge of upstream leaves them alone.

use reqwest::ResponseBuilderExt;
use tauri::http;

use super::*;

/// An answer of github.com that ended at `url`.
fn landed(url: &str) -> Response {
    http::Response::builder().url(Url::parse(url).unwrap()).body("").unwrap().into()
}

/// A release of `repo` with both files, as GitHub's API tells it.
fn release(repo: &str, tag: &str) -> serde_json::Value {
    let file = |name: &str| {
        serde_json::json!({
            "name": name, "size": 42,
            "browser_download_url": format!("https://github.com/{repo}/releases/download/{tag}/{name}"),
        })
    };
    serde_json::json!({ "tag_name": tag, "assets": [file(ASSET_NAME), file(CHECKSUMS_NAME)] })
}

#[test]
fn updates_come_from_the_forks_releases_and_from_nowhere_else() {
    // Every build knows one repository alone. That is what keeps "Allow dev updates" and the version
    // menu out of the two of upstream: `check`, `list_releases` and `install_release` open the dev
    // repository only to a build that is not pinned.
    assert_eq!(PINNED_REPO, Some(REPO));
    assert_eq!(MAIN.repo, REPO);
    // A build may still name another repository (TEQUILA_UPDATE_REPO). Nothing else does.
    if option_env!("TEQUILA_UPDATE_REPO").is_some() {
        return;
    }
    assert_eq!(REPO, "NobodyHeree/tequila");
    assert_eq!(MAIN.api(), "https://api.github.com/repos/NobodyHeree/tequila/releases/latest");
    assert_eq!(MAIN.latest_page(), "https://github.com/NobodyHeree/tequila/releases/latest");
    assert_eq!(MAIN.releases_api(), "https://api.github.com/repos/NobodyHeree/tequila/releases?per_page=20");

    for theirs in [OFFICIAL_REPO, DEV_REPO] {
        // An answer that ends at a release of theirs is refused, however new the release.
        let page = landed(&format!("https://github.com/{theirs}/releases/tag/v99.0.0"));
        let refused = github_page_info(MAIN, page).unwrap_err().to_string();
        assert!(refused.contains("valid release tag"), "{theirs}: {refused}");

        // So is a release of theirs asked for by its tag, with "Allow dev updates" on and from the version menu.
        let base = format!("https://github.com/{theirs}/releases/download/v99.0.0");
        let (zip, sums) = (format!("{base}/{ASSET_NAME}"), format!("{base}/{CHECKSUMS_NAME}"));
        for (allowed, from_menu) in [(false, false), (true, false), (false, true), (true, true)] {
            let dev_builds = dev_builds_open("v99.0.0", allowed, from_menu);
            assert!(
                validate_release_request("v99.0.0", &zip, &sums, dev_builds).is_err(),
                "{theirs}, allowed {allowed}, from the menu {from_menu}"
            );
        }

        // The Release notes page finds no files to install behind a page of theirs (`release_files`).
        for allowed in [false, true] {
            assert_eq!(release_files(&format!("https://github.com/{theirs}/releases/tag/v1.0.0"), allowed), None, "{theirs}");
        }

        // And the version menu lists none of them: their files are not the fork's.
        let list = serde_json::from_value(serde_json::json!([release(theirs, "v99.0.0")])).unwrap();
        assert!(filter_releases(MAIN, list, "0.7.2", false).is_empty(), "{theirs}");
    }
}

#[test]
fn a_tag_that_ends_in_the_edition_is_a_release_of_the_version_before_it() {
    const TAG: &str = "v99.1.2-amd-edition";
    let base = format!("https://github.com/{REPO}/releases");
    let (zip, sums) = (
        format!("{base}/download/{TAG}/{ASSET_NAME}"),
        format!("{base}/download/{TAG}/{CHECKSUMS_NAME}"),
    );

    // As the API names the release...
    let api: Response = http::Response::builder().body(release(REPO, TAG).to_string()).unwrap().into();
    let named = check_response(MAIN, api, || panic!("unexpected release fallback")).unwrap();
    // ...and as /releases/latest leads to it once the API takes no more requests.
    let limited: Response = http::Response::builder().status(403).body("").unwrap().into();
    let led = check_response(MAIN, limited, || Ok(landed(&format!("{base}/tag/{TAG}")))).unwrap();
    for info in [named, led] {
        assert!(info.update_available);
        assert_eq!(info.latest_version, "99.1.2-amd-edition");
        assert_eq!(info.release_name, TAG);
        assert_eq!(info.asset_url.as_deref(), Some(zip.as_str()));
        assert_eq!(info.checksums_url.as_deref(), Some(sums.as_str()));
        assert!(allowed_update_url(&zip) && allowed_update_url(&sums));
    }
    // Picked in the version menu, it is installed from the fork.
    let (version, source) = validate_release_request(TAG, &zip, &sums, false).unwrap();
    assert_eq!((version.as_str(), source), ("99.1.2-amd-edition", MAIN));

    // So it is from the Release notes page, which knows the release by its page.
    let files = release_files(&format!("{base}/tag/{TAG}"), false).unwrap();
    assert_eq!((files.tag(), files.asset_url.as_str(), files.checksums_url.as_str()), (TAG, zip.as_str(), sums.as_str()));

    // The repository's name is the fork's in any case, and the tag comes back as it is.
    for path in ["NobodyHeree/tequila", "nobodyheree/Tequila"] {
        let url = format!("https://github.com/{path}/releases/tag/v0.7.2-amd-edition");
        assert_eq!(
            github_release_tag("NobodyHeree/tequila", &Url::parse(&url).unwrap()),
            Some("v0.7.2-amd-edition"),
            "{path}"
        );
    }
    // The edition is not a version by itself, and not an experimental test build either.
    for tag in ["amd-edition", "v-amd-edition", "-amd-edition", "nightly-amd-edition"] {
        let url = format!("https://github.com/o/p/releases/tag/{tag}");
        assert_eq!(github_release_tag("o/p", &Url::parse(&url).unwrap()), None, "{tag}");
        assert!(!is_newer("0.0.0", tag), "{tag}");
    }
    assert!(!experimental_tag(TAG));
}

#[test]
fn what_an_older_launcher_left_out_comes_from_the_forks_own_release() {
    // A launcher up to 1.1.0 leaves out the files of 2.0.0 it does not know, and this one gets them
    // from the release it came from (`complete_release`). Only the fork has that release, under the
    // tag with the edition: without it the files would be asked for at v2.0.0 here, and never come.
    let tag = own_release_tag();
    assert_eq!(tag, format!("v{CURRENT_VERSION}-amd-edition"));
    assert_eq!(sources(true), [MAIN]);
    let base = format!("https://github.com/{}/releases/download/{tag}", MAIN.repo);
    assert!(trusted_release_asset_url(MAIN, &tag, ASSET_NAME, &format!("{base}/{ASSET_NAME}")));
    assert!(trusted_release_asset_url(MAIN, &tag, CHECKSUMS_NAME, &format!("{base}/{CHECKSUMS_NAME}")));
    // It is this very version: neither an update nor a way back.
    assert_eq!(parse_semver(&tag), parse_semver(CURRENT_VERSION));
}

#[test]
fn the_version_menu_lists_the_editions_as_full_releases() {
    let list = serde_json::json!([
        release(REPO, "v0.7.1-amd-edition"),
        release(REPO, "v1.1.0-amd-edition"),
        release(REPO, "v0.7.2-amd-edition"),
        // A release candidate stays one in the edition.
        release(REPO, "v1.2.0-rc1-amd-edition"),
    ]);
    let listed = merge_release_entries(filter_releases(MAIN, serde_json::from_value(list).unwrap(), "0.7.2", false));
    let seen: Vec<_> = listed.iter().map(|e| (e.version.as_str(), e.candidate, e.is_current, e.is_newer)).collect();
    assert_eq!(
        seen,
        [
            ("1.2.0-rc1-amd-edition", true, false, true),
            ("1.1.0-amd-edition", false, false, true),
            ("0.7.2-amd-edition", false, true, false),
            ("0.7.1-amd-edition", false, false, false),
        ]
    );
}

#[test]
fn the_edition_has_no_part_in_which_version_is_newer() {
    for (installed, tag) in [
        ("0.7.1", "v0.7.2-amd-edition"),
        ("0.7.2", "v0.7.3-amd-edition"),
        ("0.7.9", "0.7.10-amd-edition"),
        ("0.7.2", "V1.0.0-amd-edition"),
        // A pre-release is still older than its release, in the edition as outside it.
        ("0.8.0-rc.1", "v0.8.0-amd-edition"),
        ("0.8.0-rc.1-amd-edition", "v0.8.0"),
    ] {
        assert!(is_newer(installed, tag), "{installed} to {tag}");
    }
    let same = format!("v{CURRENT_VERSION}-amd-edition");
    for (installed, tag) in [
        // The release this launcher is of: it is not offered to itself.
        (CURRENT_VERSION, same.as_str()),
        ("0.7.2", "v0.7.2-amd-edition"),
        ("0.7.2-amd-edition", "v0.7.2"),
        ("0.7.2-amd-edition", "v0.7.2-amd-edition"),
        ("0.8.0-rc.1", "v0.8.0-rc.1-amd-edition"),
        // And nothing older is.
        ("0.7.2", "v0.7.1-amd-edition"),
        ("0.8.0", "v0.8.0-rc.1-amd-edition"),
    ] {
        assert!(!is_newer(installed, tag), "{installed} to {tag}");
    }
    // Another ending is a pre-release, as it was.
    assert!(!is_newer("0.7.2", "v0.7.2-amd"));
    assert!(is_newer("0.7.2-amd", "v0.7.2-amd-edition"));
}
