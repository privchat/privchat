/// Sampled on the same worker as the journal. No allocations on flush.
#[derive(Default)]
pub struct Flush {
    count: u64,
    micros: u64,
    slow: u64,
    longest: u64,
}

impl Flush {
    pub fn record(&mut self, us: u64) {
        self.count = self.count.saturating_add(1);
        self.micros = self.micros.saturating_add(us);
        self.slow = self.slow.saturating_add(u64::from(us >= 100_000));
        self.longest = self.longest.max(us);
    }

    pub fn publish(&self, name: &str, gauge: &mut impl FnMut(&str, u64)) {
        self.emit(&format!("journal_{name}"), gauge)
    }

    pub fn emit(&self, name: &str, gauge: &mut impl FnMut(&str, u64)) {
        for (key, value) in [
            ("completed_total", self.count),
            ("microseconds_total", self.micros),
            ("slow_total", self.slow),
            ("max_microseconds", self.longest),
        ] {
            gauge(&format!("{name}_{key}"), value);
        }
    }
}
