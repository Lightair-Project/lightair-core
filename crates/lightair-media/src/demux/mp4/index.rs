//! A track's sample index, kept compact: sizes (one number when they're all the same), chunks
//! (offset and first sample), decode-time runs, composition offsets (runs, or one per sample
//! when they change every sample) and sync samples. An hour of 60 fps H.264 with B-frames takes
//! about 2.6 MB (4 bytes of size and 4 of offset per frame); sequential reading walks it with a
//! [`Cursor`] in constant time per sample.

/// Sample sizes.
#[derive(Debug, Clone)]
pub(super) enum Sizes {
    Const(u32),
    Each(Vec<u32>),
}

/// A run of samples stored one after another from `offset` (an `stco` chunk, a `trun`).
#[derive(Debug, Clone, Copy)]
pub(super) struct Chunk {
    pub offset: u64,
    pub first: u32,
}

/// A run of samples with the same duration.
#[derive(Debug, Clone, Copy)]
pub(super) struct TimeRun {
    pub first: u32,
    pub delta: u32,
    /// Decode time of `first`.
    pub dts: i64,
}

/// Composition offsets (pts - dts).
#[derive(Debug, Clone)]
pub(super) enum Cts {
    None,
    /// (first sample, offset) runs.
    Runs(Vec<(u32, i32)>),
    Dense(Vec<i32>),
}

#[derive(Debug, Clone)]
pub(super) enum Sync {
    All,
    /// Sorted sample numbers.
    List(Vec<u32>),
}

#[derive(Debug, Clone)]
pub(super) struct Index {
    pub n: u32,
    pub sizes: Sizes,
    pub chunks: Vec<Chunk>,
    pub times: Vec<TimeRun>,
    pub cts: Cts,
    pub sync: Sync,
    /// Decode time just after the last sample.
    pub end_dts: i64,
}

/// One sample's place and times (before edits).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Sample {
    pub offset: u64,
    pub size: u32,
    pub dts: i64,
    pub duration: u32,
    /// pts - dts.
    pub cts: i32,
    pub sync: bool,
}

/// A position in an [`Index`] for sequential reading.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Cursor {
    pub i: u32,
    chunk: usize,
    /// Offset of sample `i`.
    offset: u64,
    run: usize,
    cts_run: usize,
    sync_pos: usize,
}

impl Index {
    pub fn empty() -> Index {
        Index {
            n: 0,
            sizes: Sizes::Const(0),
            chunks: Vec::new(),
            times: Vec::new(),
            cts: Cts::None,
            sync: Sync::All,
            end_dts: 0,
        }
    }

    pub fn size(&self, i: u32) -> u32 {
        match &self.sizes {
            Sizes::Const(s) => *s,
            Sizes::Each(v) => v.get(i as usize).copied().unwrap_or(0),
        }
    }

    fn run_of(&self, i: u32) -> usize {
        self.times.partition_point(|r| r.first <= i).saturating_sub(1)
    }

    fn chunk_of(&self, i: u32) -> usize {
        self.chunks.partition_point(|c| c.first <= i).saturating_sub(1)
    }

    pub fn dts(&self, i: u32) -> i64 {
        if i >= self.n {
            return self.end_dts;
        }
        match self.times.get(self.run_of(i)) {
            Some(r) => r.dts + (i - r.first) as i64 * r.delta as i64,
            None => 0,
        }
    }

    pub fn cts(&self, i: u32) -> i32 {
        match &self.cts {
            Cts::None => 0,
            Cts::Dense(v) => v.get(i as usize).copied().unwrap_or(0),
            Cts::Runs(r) => {
                let k = r.partition_point(|&(f, _)| f <= i);
                if k == 0 { 0 } else { r[k - 1].1 }
            }
        }
    }

    pub fn pts_media(&self, i: u32) -> i64 {
        self.dts(i) + self.cts(i) as i64
    }

    /// Sync samples, as sample numbers, when not every sample is one.
    pub fn sync_list(&self) -> Option<&[u32]> {
        match &self.sync {
            Sync::All => None,
            Sync::List(v) => Some(v),
        }
    }

    /// The last sample whose decode time is at or before `dts` (0 if none).
    pub fn sample_at_dts(&self, dts: i64) -> u32 {
        if self.n == 0 {
            return 0;
        }
        let r = self.times.partition_point(|r| r.dts <= dts).saturating_sub(1);
        let Some(run) = self.times.get(r) else { return 0 };
        let run_end = self.times.get(r + 1).map(|x| x.first).unwrap_or(self.n);
        let k = if run.delta == 0 || dts < run.dts {
            0
        } else {
            ((dts - run.dts) / run.delta as i64).min((run_end - run.first) as i64 - 1).max(0) as u32
        };
        run.first + k
    }

    pub fn cursor(&self, i: u32) -> Cursor {
        let i = i.min(self.n);
        let chunk = self.chunk_of(i);
        let mut offset = 0;
        if let Some(c) = self.chunks.get(chunk) {
            offset = c.offset;
            match &self.sizes {
                Sizes::Const(s) => offset += (i.saturating_sub(c.first)) as u64 * *s as u64,
                Sizes::Each(v) => {
                    let from = (c.first as usize).min(v.len());
                    let to = (i as usize).min(v.len());
                    offset += v[from..to].iter().map(|&s| s as u64).sum::<u64>();
                }
            }
        }
        let cts_run = match &self.cts {
            Cts::Runs(r) => r.partition_point(|&(f, _)| f <= i).saturating_sub(1),
            _ => 0,
        };
        let sync_pos = match &self.sync {
            Sync::List(v) => v.partition_point(|&s| s < i),
            Sync::All => 0,
        };
        Cursor { i, chunk, offset, run: self.run_of(i), cts_run, sync_pos }
    }

    /// The sample at the cursor (`None` past the end).
    pub fn sample(&self, c: &Cursor) -> Option<Sample> {
        if c.i >= self.n {
            return None;
        }
        let run = self.times.get(c.run)?;
        let cts = match &self.cts {
            Cts::None => 0,
            Cts::Dense(v) => v.get(c.i as usize).copied().unwrap_or(0),
            Cts::Runs(r) => match r.get(c.cts_run) {
                Some(&(f, o)) if f <= c.i => o,
                _ => 0,
            },
        };
        let sync = match &self.sync {
            Sync::All => true,
            Sync::List(v) => v.get(c.sync_pos) == Some(&c.i),
        };
        Some(Sample {
            offset: c.offset,
            size: self.size(c.i),
            dts: run.dts + (c.i - run.first) as i64 * run.delta as i64,
            duration: run.delta,
            cts,
            sync,
        })
    }

    /// The offset of the cursor's sample.
    pub fn offset(&self, c: &Cursor) -> u64 {
        c.offset
    }

    /// Moves the cursor on by one sample.
    pub fn advance(&self, c: &mut Cursor) {
        if c.i >= self.n {
            return;
        }
        c.offset += self.size(c.i) as u64;
        c.i += 1;
        if let Some(next) = self.chunks.get(c.chunk + 1)
            && next.first <= c.i
        {
            c.chunk += 1;
            while let Some(n) = self.chunks.get(c.chunk + 1)
                && n.first <= c.i
            {
                c.chunk += 1;
            }
            c.offset = self.chunks[c.chunk].offset;
        }
        while let Some(n) = self.times.get(c.run + 1)
            && n.first <= c.i
        {
            c.run += 1;
        }
        if let Cts::Runs(r) = &self.cts {
            while let Some(&(f, _)) = r.get(c.cts_run + 1)
                && f <= c.i
            {
                c.cts_run += 1;
            }
        }
        if let Sync::List(v) = &self.sync {
            while v.get(c.sync_pos).is_some_and(|&s| s < c.i) {
                c.sync_pos += 1;
            }
        }
    }

    /// Samples from the cursor to the end of its chunk and its time run (for grouping PCM).
    pub fn contiguous(&self, c: &Cursor) -> u32 {
        let chunk_end = self.chunks.get(c.chunk + 1).map(|x| x.first).unwrap_or(self.n);
        let run_end = self.times.get(c.run + 1).map(|x| x.first).unwrap_or(self.n);
        chunk_end.min(run_end).min(self.n).saturating_sub(c.i)
    }

    /// Moves the cursor on by `k` samples of constant size in one chunk (PCM).
    pub fn advance_by(&self, c: &mut Cursor, k: u32) {
        if let Sizes::Const(s) = self.sizes
            && k > 1
            && k <= self.contiguous(c)
        {
            c.offset += (k - 1) as u64 * s as u64;
            c.i += k - 1;
            self.advance(c);
            return;
        }
        for _ in 0..k {
            self.advance(c);
        }
    }

    /// Appends a fragment's run of samples stored from `offset`: (size, duration, flags-sync,
    /// composition offset) each, the first decoded at `dts`.
    pub fn push_run(&mut self, offset: u64, dts: i64, samples: &[(u32, u32, bool, i32)]) {
        if samples.is_empty() {
            return;
        }
        let first = self.n;
        self.chunks.push(Chunk { offset, first });
        let mut t = dts;
        for (k, &(size, dur, sync, cts)) in samples.iter().enumerate() {
            let i = first + k as u32;
            // Sizes.
            match &mut self.sizes {
                Sizes::Const(s) if self.n == 0 && k == 0 => *s = size,
                Sizes::Const(s) if *s == size => {}
                Sizes::Const(s) => {
                    let mut v = vec![*s; i as usize];
                    v.push(size);
                    self.sizes = Sizes::Each(v);
                }
                Sizes::Each(v) => v.push(size),
            }
            // Times.
            match self.times.last() {
                Some(r) if r.delta == dur && r.dts + (i - r.first) as i64 * r.delta as i64 == t => {}
                _ => self.times.push(TimeRun { first: i, delta: dur, dts: t }),
            }
            t += dur as i64;
            // Composition offsets.
            match &mut self.cts {
                Cts::None if cts == 0 => {}
                Cts::None => self.cts = Cts::Runs(vec![(i, cts)]),
                Cts::Runs(r) => {
                    if r.last().map(|x| x.1) != Some(cts) {
                        r.push((i, cts));
                    }
                }
                Cts::Dense(v) => v.push(cts),
            }
            // Sync samples.
            match &mut self.sync {
                Sync::All if sync => {}
                Sync::All => {
                    self.sync = Sync::List((0..i).collect());
                }
                Sync::List(v) => {
                    if sync {
                        v.push(i);
                    }
                }
            }
            self.n = i + 1;
        }
        // Runs that change every sample cost twice as much as one offset per sample.
        if let Cts::Runs(r) = &self.cts
            && r.len() as u64 * 2 > self.n as u64 + 64
        {
            let mut dense = vec![0i32; self.n as usize];
            for (k, &(f, o)) in r.iter().enumerate() {
                let end = r.get(k + 1).map(|x| x.0).unwrap_or(self.n);
                for d in dense.iter_mut().take(end as usize).skip(f as usize) {
                    *d = o;
                }
            }
            self.cts = Cts::Dense(dense);
        }
        self.end_dts = t;
    }

    /// The most negative composition offset (0 when none is negative): decode times move back by
    /// it so no sample decodes after it's shown.
    pub fn min_cts(&self) -> i32 {
        match &self.cts {
            Cts::None => 0,
            Cts::Runs(r) => r.iter().map(|x| x.1).min().unwrap_or(0).min(0),
            Cts::Dense(v) => v.iter().copied().min().unwrap_or(0).min(0),
        }
    }

    /// Sum of all durations.
    pub fn total_duration(&self) -> i64 {
        self.end_dts - self.times.first().map(|r| r.dts).unwrap_or(0)
    }

    /// The most common sample duration (for a frame rate when the index is irregular).
    pub fn typical_delta(&self) -> u32 {
        let mut best = (0u32, 0u32);
        for (k, r) in self.times.iter().enumerate() {
            let end = self.times.get(k + 1).map(|x| x.first).unwrap_or(self.n);
            let count = end.saturating_sub(r.first);
            if count > best.1 {
                best = (r.delta, count);
            }
        }
        best.0
    }
}
