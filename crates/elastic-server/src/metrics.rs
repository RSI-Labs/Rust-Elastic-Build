use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Debug, Default)]
pub struct Metrics {
    pub requests: AtomicU64,
    pub cache_hits: AtomicU64,
    pub cache_misses: AtomicU64,
    pub actions_enqueued: AtomicU64,
    pub actions_deduplicated: AtomicU64,
    pub actions_completed: AtomicU64,
    pub actions_failed: AtomicU64,
    pub gc_runs: AtomicU64,
    pub webhooks_sent: AtomicU64,
    pub notify_failures: AtomicU64,
}

impl Metrics {
    pub fn inc(counter: &AtomicU64) {
        counter.fetch_add(1, Ordering::Relaxed);
    }

    pub fn get(counter: &AtomicU64) -> u64 {
        counter.load(Ordering::Relaxed)
    }

    pub fn prometheus(&self) -> String {
        let mut output = String::new();
        let counters = [
            ("elastic_requests_total", &self.requests),
            ("elastic_cache_hits_total", &self.cache_hits),
            ("elastic_cache_misses_total", &self.cache_misses),
            ("elastic_actions_enqueued_total", &self.actions_enqueued),
            (
                "elastic_actions_deduplicated_total",
                &self.actions_deduplicated,
            ),
            ("elastic_actions_completed_total", &self.actions_completed),
            ("elastic_actions_failed_total", &self.actions_failed),
            ("elastic_gc_runs_total", &self.gc_runs),
            ("elastic_webhooks_sent_total", &self.webhooks_sent),
            ("elastic_webhook_failures_total", &self.notify_failures),
        ];
        for (name, counter) in counters {
            output.push_str(&format!(
                "# TYPE {name} counter\n{name} {}\n",
                Self::get(counter)
            ));
        }
        output
    }
}
