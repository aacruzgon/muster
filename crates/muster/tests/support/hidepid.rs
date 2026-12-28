//! Whether this `/proc` hides processes, as on the CI runners (`ProtectProc=invisible` in
//! `deploy/ci-runner/setup-runner.sh`).

/// The `hidepid` mode this process's `/proc` is mounted with, `None` if it has none
/// (`off`, `0`): `noaccess` (`1`), `invisible` (`2`) or `ptraceable` (`4`).
pub(crate) fn proc_hidepid() -> Option<String> {
    let mountinfo = std::fs::read_to_string("/proc/self/mountinfo").unwrap();
    // `ID PARENT MAJOR:MINOR ROOT POINT OPTIONS [OPTIONAL...] - TYPE SOURCE SUPER`: the
    // last mount on `/proc` is the one seen.
    mountinfo
        .lines()
        .filter_map(|line| {
            let (mount, filesystem) = line.split_once(" - ")?;
            let point = mount.split(' ').nth(4)?;
            let mut filesystem = filesystem.split(' ');
            let kind = filesystem.next()?;
            let options = filesystem.nth(1)?;
            (point == "/proc" && kind == "proc").then_some(options.to_owned())
        })
        .next_back()?
        .split(',')
        .find_map(|o| o.strip_prefix("hidepid="))
        .filter(|mode| !matches!(*mode, "off" | "0"))
        .map(str::to_owned)
}
