//! The part of the Prometheus text format `musterd`'s `/metrics` uses: samples with
//! labels, and histograms as cumulative buckets (docs/operations.md, "Metrics").
//! Counters and histograms count from `musterd`'s start.

/// One sample: a metric's name, its labels, its value.
#[derive(Debug, Clone, PartialEq)]
struct Sample {
    name: String,
    labels: Vec<(String, String)>,
    value: f64,
}

impl Sample {
    fn label(&self, key: &str) -> Option<&str> {
        self.labels
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }
}

/// A parsed scrape.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Scrape {
    samples: Vec<Sample>,
}

impl Scrape {
    /// Parses `text`. A line it can't read is skipped: the names are outside `/v1`'s
    /// contract, so a newer server may add what this build doesn't know.
    pub fn parse(text: &str) -> Self {
        let samples = text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .filter_map(parse_line)
            .collect();
        Self { samples }
    }

    /// Whether any sample of `name` is present.
    pub fn has(&self, name: &str) -> bool {
        self.samples.iter().any(|s| s.name == name)
    }

    /// The sum of every sample of `name`; none when there is none.
    pub fn sum(&self, name: &str) -> Option<f64> {
        self.sum_where(name, |_| true)
    }

    /// The sum of the samples of `name` whose label `key` is `value`.
    pub fn sum_by(&self, name: &str, key: &str, value: &str) -> Option<f64> {
        self.sum_where(name, |s| s.label(key) == Some(value))
    }

    fn sum_where(&self, name: &str, keep: impl Fn(&Sample) -> bool) -> Option<f64> {
        self.samples
            .iter()
            .filter(|s| s.name == name && keep(s))
            .map(|s| s.value)
            .reduce(|a, b| a + b)
    }

    /// Each value of label `key` among the samples of `name`, with their summed value,
    /// in the order first seen.
    pub fn by_label(&self, name: &str, key: &str) -> Vec<(String, f64)> {
        let mut out: Vec<(String, f64)> = Vec::new();
        for s in self.samples.iter().filter(|s| s.name == name) {
            let Some(v) = s.label(key) else { continue };
            match out.iter_mut().find(|(k, _)| k == v) {
                Some((_, sum)) => *sum += s.value,
                None => out.push((v.to_owned(), s.value)),
            }
        }
        out
    }

    /// The `q` quantile (0 to 1) of histogram `name` over the series whose label `key`
    /// is one of `values` (all series when `values` is empty), interpolated within its
    /// bucket as Prometheus's `histogram_quantile` does. None when nothing was observed.
    pub fn quantile(&self, name: &str, key: &str, values: &[&str], q: f64) -> Option<f64> {
        let bucket = format!("{name}_bucket");
        let mut edges: Vec<(f64, f64)> = Vec::new();
        for s in self.samples.iter().filter(|s| s.name == bucket) {
            if !values.is_empty() && !s.label(key).is_some_and(|v| values.contains(&v)) {
                continue;
            }
            let Some(le) = s.label("le").and_then(parse_number) else {
                continue;
            };
            // The edges are the server's own spelling of each bucket, parsed alike, so
            // one edge in two series is the same number exactly.
            match edges.iter_mut().find(|(e, _)| e.total_cmp(&le).is_eq()) {
                Some((_, count)) => *count += s.value,
                None => edges.push((le, s.value)),
            }
        }
        edges.sort_by(|a, b| a.0.total_cmp(&b.0));
        let total = edges.last()?.1;
        if total <= 0.0 {
            return None;
        }
        let rank = q.clamp(0.0, 1.0) * total;
        let mut below = (0.0, 0.0);
        for &(le, count) in &edges {
            if count >= rank {
                if le.is_infinite() {
                    // Past the last finite edge: that edge is the best that can be said.
                    return Some(below.0);
                }
                let span = count - below.1;
                let share = if span > 0.0 {
                    (rank - below.1) / span
                } else {
                    1.0
                };
                return Some(below.0 + (le - below.0) * share);
            }
            below = (le, count);
        }
        Some(below.0)
    }
}

fn parse_number(text: &str) -> Option<f64> {
    match text {
        "+Inf" | "Inf" => Some(f64::INFINITY),
        "-Inf" => Some(f64::NEG_INFINITY),
        _ => text.parse().ok(),
    }
}

fn parse_line(line: &str) -> Option<Sample> {
    let (head, value) = line.rsplit_once(' ')?;
    let value = parse_number(value.trim())?;
    let head = head.trim();
    let (name, labels) = match head.split_once('{') {
        Some((name, rest)) => (name, parse_labels(rest.strip_suffix('}')?)?),
        None => (head, Vec::new()),
    };
    Some(Sample {
        name: name.to_owned(),
        labels,
        value,
    })
}

fn parse_labels(text: &str) -> Option<Vec<(String, String)>> {
    let mut out = Vec::new();
    let mut rest = text.trim();
    while !rest.is_empty() {
        let (key, after) = rest.split_once('=')?;
        let after = after.strip_prefix('"')?;
        let mut value = String::new();
        let mut chars = after.char_indices();
        let end = loop {
            let (i, c) = chars.next()?;
            match c {
                '\\' => {
                    let (_, escaped) = chars.next()?;
                    value.push(match escaped {
                        'n' => '\n',
                        other => other,
                    });
                }
                '"' => break i,
                other => value.push(other),
            }
        };
        out.push((key.trim().to_owned(), value));
        rest = after[end + 1..].trim_start_matches(',').trim();
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::Scrape;

    const TEXT: &str = r#"
# TYPE muster_request_duration_seconds histogram
muster_request_duration_seconds_bucket{command="ready",le="0.005"} 10
muster_request_duration_seconds_bucket{command="ready",le="0.01"} 90
muster_request_duration_seconds_bucket{command="ready",le="0.02"} 100
muster_request_duration_seconds_bucket{command="ready",le="+Inf"} 100
muster_request_duration_seconds_bucket{command="claim",le="0.005"} 0
muster_request_duration_seconds_bucket{command="claim",le="0.01"} 0
muster_request_duration_seconds_bucket{command="claim",le="0.02"} 0
muster_request_duration_seconds_bucket{command="claim",le="+Inf"} 4
muster_memory_working_set_bytes{process="musterd"} 412000000
muster_memory_working_set_bytes{process="surrealdb"} 498000000
muster_lease_expiries_total 3
"#;

    #[test]
    fn a_quantile_interpolates_within_its_bucket() {
        let s = Scrape::parse(TEXT);
        let p95 = s
            .quantile(
                "muster_request_duration_seconds",
                "command",
                &["ready"],
                0.95,
            )
            .unwrap();
        assert!((p95 - 0.015).abs() < 1e-9, "{p95}");
    }

    #[test]
    fn a_quantile_past_the_last_edge_is_that_edge() {
        let s = Scrape::parse(TEXT);
        let p95 = s
            .quantile(
                "muster_request_duration_seconds",
                "command",
                &["claim"],
                0.95,
            )
            .unwrap();
        assert!((p95 - 0.02).abs() < 1e-9, "{p95}");
    }

    #[test]
    fn nothing_observed_has_no_quantile() {
        let s = Scrape::parse(TEXT);
        assert_eq!(
            s.quantile(
                "muster_request_duration_seconds",
                "command",
                &["close"],
                0.95
            ),
            None
        );
    }

    #[test]
    fn labels_and_plain_samples_are_read() {
        let s = Scrape::parse(TEXT);
        assert_eq!(s.sum("muster_lease_expiries_total"), Some(3.0));
        assert_eq!(
            s.by_label("muster_memory_working_set_bytes", "process"),
            vec![
                ("musterd".to_owned(), 412_000_000.0),
                ("surrealdb".to_owned(), 498_000_000.0)
            ]
        );
        assert!(!s.has("muster_notices_total"));
    }
}
