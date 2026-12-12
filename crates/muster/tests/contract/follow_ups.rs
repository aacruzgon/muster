//! What C3 settled after C2's audit (#37), each checked through the real binary, with a
//! test that fails without it.

use serde_json::Value;

use super::rig::{MACHINE_TOKEN, Rig, Stub};

fn ids(document: &Value, key: &str) -> Vec<String> {
    document[key]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["id"].as_str().unwrap().to_owned())
        .collect()
}

/// Two projects, one task in each.
fn two_projects(r: &Rig) {
    r.add_project("uwb");
    r.add_project("web");
    r.create("uwb", "Relay the frames");
    r.create("web", "Relay the page");
}

#[test]
fn with_no_project_and_no_repo_ready_list_search_and_claim_span_every_project() {
    let r = Rig::new();
    two_projects(&r);
    assert_eq!(ids(&r.json(&["ready"]), "tasks"), ["uwb-1", "web-1"]);
    assert_eq!(ids(&r.json(&["list"]), "tasks"), ["uwb-1", "web-1"]);
    let found = r.json(&["search", "relay"]);
    let hits: Vec<&str> = found["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["task"]["id"].as_str().unwrap())
        .collect();
    assert_eq!(hits.len(), 2, "{hits:?}");
    assert!(
        hits.contains(&"uwb-1") && hits.contains(&"web-1"),
        "{hits:?}"
    );
    // `claim` with no id takes the top ready task of any project: the older one first.
    assert_eq!(r.json(&["--agent", "w-1", "claim"])["task"], "uwb-1");
    assert_eq!(r.json(&["--agent", "w-2", "claim"])["task"], "web-1");
    // A project, when one is given, narrows them.
    let r = Rig::new();
    two_projects(&r);
    assert_eq!(
        ids(&r.json(&["--project", "web", "ready"]), "tasks"),
        ["web-1"]
    );
    assert_eq!(
        ids(&r.json(&["--project", "web", "list"]), "tasks"),
        ["web-1"]
    );
    assert_eq!(
        r.json(&["--project", "web", "--agent", "w-1", "claim"])["task"],
        "web-1"
    );
}

#[test]
fn a_date_for_defer_is_midnight_utc_whatever_the_machines_time_zone() {
    for zone in [
        "UTC",
        "America/Los_Angeles",
        "Asia/Tokyo",
        "Pacific/Kiritimati",
    ] {
        let r = Rig::new();
        r.add_project("uwb");
        r.create("uwb", "t");
        let run = r.run_with(
            &["--json", "defer", "uwb-1", "--until", "2027-01-01"],
            "",
            &[("TZ", zone)],
        );
        assert_eq!(
            run.document()["defer_until"],
            "2027-01-01T00:00:00Z",
            "{zone}"
        );
    }
    let r = Rig::new();
    r.add_project("uwb");
    r.create("uwb", "t");
    let at = r.json(&["defer", "uwb-1", "--until", "2027-01-01T09:30:00+02:00"]);
    assert_eq!(at["defer_until"], "2027-01-01T07:30:00Z");
}

#[test]
fn an_edit_with_nothing_to_change_is_exit_1_and_nothing_is_sent() {
    let r = Rig::new();
    let stub = Stub::answering("200 OK", &[], "{}");
    r.point_at(&stub.url, MACHINE_TOKEN);
    let run = r.run(&["--json", "edit", "uwb-1"]);
    assert_eq!(run.code, 1, "{run:?}");
    // The command judged the edit itself: that is what it says, not a server's problem.
    assert!(
        run.problem()["detail"]
            .as_str()
            .unwrap()
            .contains("nothing to change")
    );
    assert_eq!(stub.requests(), 0, "the server was asked");
    // The same with a field is sent.
    let run = r.run(&["--json", "edit", "uwb-1", "--title", "x"]);
    assert_ne!(run.code, 1, "{run:?}");
    assert_eq!(stub.requests(), 1);
}

/// Points the checkout's `origin` at `url`.
fn set_origin(r: &Rig, url: &str) {
    let status = std::process::Command::new("git")
        .arg("-C")
        .arg(r.work())
        .args(["remote", "set-url", "origin", url])
        .status()
        .unwrap();
    assert!(status.success());
}

#[test]
fn a_remote_on_a_self_hosted_server_keeps_the_case_of_its_path() {
    let r = Rig::new();
    r.add_project("uwb");
    r.add_project("web");
    r.init_repo("git@git.example.com:Org/Repo.git");
    r.json(&["project", "map", "uwb"]);
    // The host ignores case; the path, on a host not known to, does not.
    set_origin(&r, "https://GIT.Example.com/Org/Repo");
    assert_eq!(r.json(&["create", "t"])["id"], "uwb-1");
    set_origin(&r, "https://git.example.com/org/repo");
    let run = r.run(&["--json", "create", "t"]);
    assert_eq!(run.code, 1, "{run:?}");
    assert!(
        run.problem()["detail"]
            .as_str()
            .unwrap()
            .contains("project")
    );
    // It is another repository, which another project can map.
    r.json(&["project", "map", "web"]);
    assert_eq!(r.json(&["create", "t"])["id"], "web-1");
    // GitHub ignores case in the path, so the same two spellings are one repository there.
    set_origin(&r, "git@github.com:Org/Repo.git");
    r.json(&["project", "map", "uwb"]);
    set_origin(&r, "https://github.com/org/repo");
    let run = r.run(&["--json", "project", "map", "web"]);
    assert_eq!(run.code, 1, "{run:?}");
    assert!(run.problem()["detail"].as_str().unwrap().contains("uwb"));
}

#[test]
fn a_remote_a_project_maps_is_refused_to_another_and_a_repeat_maps_nothing_new() {
    let r = Rig::new();
    r.add_project("uwb");
    r.add_project("web");
    r.init_repo("git@github.com:aacruzgon/uwb.git");
    r.json(&["project", "map", "uwb"]);
    // The same project again, in another spelling: still one repo.
    set_origin(&r, "https://GitHub.com/AACruzgon/UWB");
    r.json(&["project", "map", "uwb"]);
    let repos = r.json(&["project", "list"]);
    let uwb = repos["projects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["key"] == "uwb")
        .unwrap();
    assert_eq!(uwb["repos"].as_array().unwrap().len(), 1, "{repos}");
    // Another project is refused, and says which holds it.
    let run = r.run(&["--json", "project", "map", "web"]);
    assert_eq!(run.code, 1, "{run:?}");
    assert!(run.problem()["detail"].as_str().unwrap().contains("uwb"));
    // A path is one project's per machine and path.
    r.json(&["project", "map", "uwb", "--path"]);
    let run = r.run(&["--json", "project", "map", "web", "--path"]);
    assert_eq!(run.code, 1, "{run:?}");
}

#[test]
fn a_remote_matches_whatever_its_case_and_an_ssh_host_alias_needs_a_path_mapping() {
    let r = Rig::new();
    r.add_project("uwb");
    r.init_repo("git@GitHub.com:AACruzgon/Muster.git");
    r.json(&["project", "map", "uwb"]);
    let set_origin = |url: &str| set_origin(&r, url);
    set_origin("https://github.com/aacruzgon/muster");
    assert_eq!(r.json(&["create", "t"])["id"], "uwb-1");
    // An ssh host alias is no host name: the remote maps nothing, and the command says so.
    set_origin("git@github-work:aacruzgon/muster.git");
    let run = r.run(&["--json", "create", "t"]);
    assert_eq!(run.code, 1, "{run:?}");
    assert!(
        run.problem()["detail"]
            .as_str()
            .unwrap()
            .contains("project")
    );
    // Mapping the path instead works.
    r.json(&["project", "map", "uwb", "--path"]);
    assert_eq!(r.json(&["create", "t"])["id"], "uwb-2");
}

#[test]
fn a_failure_of_the_working_directory_is_internal_exit_9() {
    let r = Rig::new();
    let run = r.run_in_removed_directory(&["--json", "status"]);
    assert_eq!(run.code, 9, "{run:?}");
    let problem = run.problem();
    assert_eq!(problem["code"], 9);
    assert_eq!(problem["title"], "Internal error");
    assert!(
        problem["detail"]
            .as_str()
            .unwrap()
            .contains("current directory"),
        "{problem}"
    );
}

fn cache_files(dir: &std::path::Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect()
}

#[test]
fn the_cache_directory_comes_from_the_environment_the_binary_was_given() {
    let r = Rig::new();
    r.add_project("uwb");
    r.init_repo("git@github.com:aacruzgon/uwb.git");
    r.json(&["project", "map", "uwb"]);
    let elsewhere = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let (xdg, home_dir) = (
        elsewhere.path().to_str().unwrap(),
        home.path().to_str().unwrap(),
    );
    // `XDG_CACHE_HOME` names it.
    assert_eq!(
        r.run_with(&["--json", "create", "a"], "", &[("XDG_CACHE_HOME", xdg)])
            .code,
        0
    );
    let named = cache_files(&elsewhere.path().join("muster"));
    assert_eq!(named.len(), 1, "{named:?}");
    assert!(named[0].starts_with("projects-"), "{named:?}");
    // Without it, `$HOME/.cache/muster` does; HOME is the environment's, not the user's.
    let env = [
        ("XDG_CACHE_HOME", ""),
        ("HOME", home_dir),
        ("XDG_CONFIG_HOME", r.config_home()),
    ];
    assert_eq!(r.run_with(&["--json", "create", "b"], "", &env).code, 0);
    assert_eq!(
        cache_files(&home.path().join(".cache").join("muster")),
        named
    );
    // A relative one is ignored, so nothing lands in the working directory.
    let env = [("XDG_CACHE_HOME", "cache"), ("HOME", "")];
    assert_eq!(r.run_with(&["--json", "create", "c"], "", &env).code, 0);
    assert!(!r.work().join("cache").exists());
}

/// `list` answers a page at a time (#151), and the command line follows `next` to the end, so
/// a project of more than one default page (100) lists whole; `--limit` or `--after` asks for
/// one page, and then the answer says where the next starts.
#[test]
fn list_follows_the_pages_to_the_end_unless_one_page_is_asked_for() {
    let r = Rig::new();
    r.add_project("uwb");
    for n in 1..=101 {
        r.create("uwb", &format!("Task {n}"));
    }
    let all = r.json(&["list"]);
    let want: Vec<String> = (1..=101).map(|n| format!("uwb-{n}")).collect();
    assert_eq!(ids(&all, "tasks"), want);
    assert!(all.get("next").is_none(), "{all}");
    let text = r.run(&["--project", "uwb", "list"]);
    assert_eq!(text.code, 0, "{text:?}");
    assert!(text.stdout.contains("uwb-101"), "{text:?}");
    assert!(!text.stdout.contains("more:"), "{text:?}");
    let page = r.json(&["list", "--limit", "2"]);
    assert_eq!(ids(&page, "tasks"), ["uwb-1", "uwb-2"]);
    assert_eq!(page["next"], "uwb-2");
    let text = r.run(&["list", "--limit", "2"]);
    assert!(text.stdout.ends_with("more: --after uwb-2\n"), "{text:?}");
    // A page of more than 500 is refused, not cut down.
    let over = r.run(&["list", "--limit", "501"]);
    assert_eq!(over.code, 1, "{over:?}");
    assert!(over.stdout.is_empty(), "{over:?}");
    let last = r.json(&["list", "--after", "uwb-100"]);
    assert_eq!(ids(&last, "tasks"), ["uwb-101"]);
    assert!(last.get("next").is_none(), "{last}");
}
