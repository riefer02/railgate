//! A deliberately small reader for the Prometheus text this process already
//! renders. The admin dashboard needs sums, one gauge and one histogram
//! quantile; pulling in a full Prometheus parser would add a dependency and a
//! second metric vocabulary for no benefit.
//!
//! This is a read model, never a control path. A line it cannot understand is
//! skipped, and the dashboard shows the missing value as unknown rather than
//! inventing one.

pub(crate) struct MetricsSnapshot {
    samples: Vec<Sample>,
}

struct Sample {
    name: String,
    labels: Vec<(String, String)>,
    value: f64,
}

impl MetricsSnapshot {
    pub(crate) fn parse(text: &str) -> Self {
        let samples = text
            .lines()
            .filter_map(parse_sample)
            .collect();
        Self { samples }
    }

    /// Sum every series of `name`. For a histogram this is its `_count`.
    pub(crate) fn total(&self, name: &str) -> f64 {
        self.matching(name, |_| true)
    }

    /// Sum the series of `name` whose `label` matches `predicate`.
    pub(crate) fn total_matching(
        &self,
        name: &str,
        label: &str,
        predicate: impl Fn(&str) -> bool,
    ) -> f64 {
        self.matching(name, |sample| {
            sample
                .label(label)
                .is_some_and(&predicate)
        })
    }

    /// The most recent sample for a gauge with a single series.
    pub(crate) fn value(&self, name: &str) -> Option<f64> {
        self.samples
            .iter()
            .rev()
            .find(|sample| sample.name == name)
            .map(|sample| sample.value)
    }

    /// Cumulative histogram buckets, sorted by their upper bound.
    pub(crate) fn buckets(&self, bucket_name: &str) -> Vec<(f64, f64)> {
        let mut buckets: Vec<(f64, f64)> = self
            .samples
            .iter()
            .filter(|sample| sample.name == bucket_name)
            .filter_map(|sample| {
                let bound = parse_value(sample.label("le")?)?;
                Some((bound, sample.value))
            })
            .collect();

        buckets.sort_by(|left, right| left.0.total_cmp(&right.0));
        buckets
    }

    /// Prometheus' standard linear interpolation over cumulative buckets.
    /// Times out of range are clamped to the nearest observed bucket.
    pub(crate) fn quantile(&self, bucket_name: &str, quantile: f64) -> Option<(f64, u64)> {
        let buckets = self.buckets(bucket_name);
        let total = buckets
            .last()
            .map(|(_, count)| *count)
            .filter(|count| *count > 0.0)?;

        quantile_from_buckets(&buckets, quantile).map(|value| (value, total as u64))
    }

    fn matching(&self, name: &str, predicate: impl Fn(&Sample) -> bool) -> f64 {
        let total: f64 = self
            .samples
            .iter()
            .filter(|sample| sample.name == name && predicate(sample))
            .map(|sample| sample.value)
            .sum();

        // An empty sum can be negative zero, which prints as "-0" in the
        // operator page. Normalize it once here instead of at every call site.
        if total == 0.0 { 0.0 } else { total }
    }
}

pub(crate) fn quantile_from_buckets(buckets: &[(f64, f64)], quantile: f64) -> Option<f64> {
    let total = buckets
        .last()
        .map(|(_, count)| *count)
        .filter(|count| *count > 0.0)?;
    let rank = (quantile.clamp(0.0, 1.0) * total).max(0.0);

    let mut previous_bound = 0.0;
    let mut previous_count = 0.0;

    for &(bound, count) in buckets {
        if count >= rank {
            let estimate = if bound.is_infinite() {
                previous_bound
            } else {
                let in_bucket = (count - previous_count).max(0.0);
                if in_bucket == 0.0 {
                    bound
                } else {
                    previous_bound
                        + (bound - previous_bound) * ((rank - previous_count) / in_bucket)
                }
            };

            return Some(estimate.max(0.0));
        }

        previous_bound = bound;
        previous_count = count;
    }

    None
}

impl Sample {
    fn label(&self, name: &str) -> Option<&str> {
        self.labels
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }
}

fn parse_sample(line: &str) -> Option<Sample> {
    let line = line.trim();

    if line.is_empty() || line.starts_with('#') {
        return None;
    }

    let (head, rest) = line.split_once(char::is_whitespace)?;
    let value = parse_value(rest.split_whitespace().next()?)?;

    let (name, labels) = match head.split_once('{') {
        Some((name, labels)) => (name, parse_labels(labels.strip_suffix('}')?)),
        None => (head, Vec::new()),
    };

    (!name.is_empty()).then(|| Sample {
        name: name.to_owned(),
        labels,
        value,
    })
}

fn parse_labels(raw: &str) -> Vec<(String, String)> {
    let mut labels = Vec::new();
    let mut characters = raw.chars().peekable();

    while characters.peek().is_some() {
        while characters
            .peek()
            .is_some_and(|character| character.is_whitespace() || *character == ',')
        {
            characters.next();
        }

        // `take_while` consumes the `=`, so the quote is the next character.
        let key: String = characters
            .by_ref()
            .take_while(|character| *character != '=')
            .collect();
        let key = key.trim();

        if key.is_empty() || characters.next() != Some('"') {
            break;
        }

        let mut value = String::new();
        let mut closed = false;

        while let Some(character) = characters.next() {
            match character {
                '\\' => {
                    if let Some(escaped) = characters.next() {
                        value.push(escaped);
                    }
                }
                '"' => {
                    closed = true;
                    break;
                }
                _ => value.push(character),
            }
        }

        if !closed {
            break;
        }

        labels.push((key.to_owned(), value));
    }

    labels
}

fn parse_value(raw: &str) -> Option<f64> {
    match raw {
        "+Inf" | "Inf" => Some(f64::INFINITY),
        "-Inf" => Some(f64::NEG_INFINITY),
        "NaN" => Some(f64::NAN),
        _ => raw.parse().ok(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metric_names;

    fn sample_text() -> String {
        let requests = metric_names::REQUESTS_TOTAL;
        let duration = metric_names::REQUEST_DURATION_SECONDS;
        let ready = metric_names::READY;

        format!(
            r#"
# HELP {requests} Requests.
# TYPE {requests} counter
{requests}{{method="GET",status="200"}} 90
{requests}{{method="POST",status="500"}} 7
{requests}{{method="POST",status="503"}} 3
{ready} 1
{duration}_bucket{{le="0.005"}} 50
{duration}_bucket{{le="0.01"}} 80
{duration}_bucket{{le="0.05"}} 99
{duration}_bucket{{le="+Inf"}} 100
"#
        )
    }

    #[test]
    fn sums_series_and_filters_by_label() {
        let snapshot = MetricsSnapshot::parse(&sample_text());

        assert_eq!(snapshot.total(metric_names::REQUESTS_TOTAL), 100.0);
        assert_eq!(
            snapshot.total_matching(metric_names::REQUESTS_TOTAL, "status", |status| {
                status.starts_with('5')
            }),
            10.0
        );
        assert_eq!(snapshot.value(metric_names::READY), Some(1.0));
    }

    #[test]
    fn interpolates_a_histogram_quantile() {
        let snapshot = MetricsSnapshot::parse(&sample_text());
        let bucket = format!("{}_bucket", metric_names::REQUEST_DURATION_SECONDS);

        let (p50, count) = snapshot
            .quantile(&bucket, 0.50)
            .expect("p50");
        assert_eq!(count, 100);
        assert!((p50 - 0.005).abs() < 1e-9, "p50 was {p50}");

        let (p99, _) = snapshot
            .quantile(&bucket, 0.99)
            .expect("p99");
        assert!(p99 > 0.01 && p99 <= 0.05, "p99 was {p99}");
    }

    #[test]
    fn skips_lines_it_cannot_read_instead_of_failing_the_page() {
        let text = format!(
            "{}{{status=\"200\"}} 1\nnot a sample\n{} 0\n",
            metric_names::REQUESTS_TOTAL,
            metric_names::READY,
        );
        let snapshot = MetricsSnapshot::parse(&text);

        assert_eq!(snapshot.total(metric_names::REQUESTS_TOTAL), 1.0);
        assert_eq!(snapshot.value(metric_names::READY), Some(0.0));
    }
}
