//! The receipt the Mac's P7 job writes to this host after a copy or a drill
//! (docs/runbook.md, "The receipt"). Only what the checks judge is read.

use std::io;
use std::path::Path;

use jiff::Timestamp;
use serde::Deserialize;

/// `p7-receipt.json`. Either section is missing until its first run.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct Receipt {
    pub(crate) copy: Option<VerifiedCopy>,
    pub(crate) drill: Option<Drill>,
}

/// The last copy to the P7 that was verified.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct VerifiedCopy {
    pub(crate) time: Timestamp,
}

/// The last decrypt drill, and the last one that passed.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct Drill {
    pub(crate) time: Timestamp,
    pub(crate) result: DrillResult,
    /// Only a pass moves it; missing until one has.
    pub(crate) passed_time: Option<Timestamp>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DrillResult {
    Passed,
    Failed,
    /// The export's schema is older than the Mac's `musterd`, so it was skipped.
    NotVerified,
}

/// The receipt at `path`, or `None` where there is none: only a host whose backups the P7
/// job copies has one. A file that isn't a receipt is an error, not an absence.
pub(crate) async fn read(path: &Path) -> Option<io::Result<Receipt>> {
    match tokio::fs::read(path).await {
        Ok(bytes) => Some(serde_json::from_slice(&bytes).map_err(io::Error::from)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => Some(Err(error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(time: &str) -> Timestamp {
        time.parse().unwrap()
    }

    async fn written(content: &str) -> Option<io::Result<Receipt>> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p7-receipt.json");
        std::fs::write(&path, content).unwrap();
        read(&path).await
    }

    #[tokio::test]
    async fn the_runbooks_receipt_is_read() {
        // docs/runbook.md's example, as `p7-backup` writes it.
        let receipt = written(
            r#"{
              "copy": {
                "time": "2026-12-10T08:00:03Z",
                "file": "muster-20261210T080000Z.surql.zst.age",
                "export_time": "2026-12-10T08:00:00Z",
                "sha256": "…"
              },
              "drill": {
                "time": "2026-12-10T08:00:09Z",
                "result": "passed",
                "file": "muster-20261210T080000Z.surql.zst.age",
                "passed_time": "2026-12-10T08:00:09Z"
              }
            }"#,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            receipt,
            Receipt {
                copy: Some(VerifiedCopy {
                    time: at("2026-12-10T08:00:03Z")
                }),
                drill: Some(Drill {
                    time: at("2026-12-10T08:00:09Z"),
                    result: DrillResult::Passed,
                    passed_time: Some(at("2026-12-10T08:00:09Z")),
                }),
            }
        );
    }

    #[tokio::test]
    async fn a_drill_that_didnt_pass_keeps_the_earlier_pass_if_there_was_one() {
        // A failure that never reached a file names none.
        let failed = written(
            r#"{"drill":{"detail":"the P7 has no copy","file":null,"result":"failed","time":"2026-12-10T08:00:09Z"}}"#,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(failed.copy, None);
        let drill = failed.drill.unwrap();
        assert_eq!(drill.result, DrillResult::Failed);
        assert_eq!(drill.passed_time, None);

        let skipped = written(
            r#"{"drill":{"detail":"not verified: skipped older schema","file":"muster-20261210T080000Z.surql.zst.age","passed_time":"2026-12-03T08:00:09Z","result":"not_verified","time":"2026-12-10T08:00:09Z"}}"#,
        )
        .await
        .unwrap()
        .unwrap();
        let drill = skipped.drill.unwrap();
        assert_eq!(drill.result, DrillResult::NotVerified);
        assert_eq!(drill.passed_time, Some(at("2026-12-03T08:00:09Z")));
    }

    #[tokio::test]
    async fn no_file_is_no_receipt_and_a_broken_one_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        assert!(read(&dir.path().join("p7-receipt.json")).await.is_none());
        for broken in [
            "",
            "{\"copy\":",
            r#"{"copy":{"time":"yesterday"}}"#,
            r#"{"drill":{"time":"2026-12-10T08:00:09Z","result":"skipped"}}"#,
        ] {
            assert!(written(broken).await.unwrap().is_err(), "{broken}");
        }
    }
}
