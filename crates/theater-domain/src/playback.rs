use crate::{Content, Delivery, Epoch, Event, Generation, MediaMs, Scope, Track};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Observed {
    pub start: MediaMs,
    pub end: MediaMs,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Progress {
    #[default]
    Pending,
    /// Everything up to here is examined and settled.
    Through(MediaMs),
    /// Input is examined up to `examined`, but an event that is still being formed may
    /// start as early as `settled`.
    Split {
        settled: MediaMs,
        examined: MediaMs,
    },
    Failed,
}
impl Progress {
    fn marks(self) -> Option<(MediaMs, MediaMs)> {
        match self {
            Self::Through(t) => Some((t, t)),
            Self::Split { settled, examined } => Some((settled, examined)),
            Self::Pending | Self::Failed => None,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum PlaybackError {
    Stale,
    InvalidSpan,
    Regression,
    Failed,
}

/// Watched spans kept per epoch. Forgetting the oldest only ever withholds events.
pub const SPANS: usize = 1024;

#[derive(Debug)]
pub struct Playback {
    scope: Scope,
    watched: Vec<Observed>,
    /// Once set, nothing that needs input behind it is public, watched or not.
    released: Option<MediaMs>,
    video: Progress,
    audio: Progress,
}

impl Playback {
    pub fn new(scope: Scope) -> Self {
        Self {
            scope,
            watched: Vec::new(),
            released: None,
            video: Progress::Pending,
            audio: Progress::Pending,
        }
    }
    pub fn scope(&self) -> &Scope {
        &self.scope
    }
    pub fn watched(&self) -> &[Observed] {
        &self.watched
    }

    /// Only accept a contiguous interval proven by the telemetry layer.
    pub fn observe(&mut self, scope: &Scope, mut span: Observed) -> Result<(), PlaybackError> {
        if scope != &self.scope {
            return Err(PlaybackError::Stale);
        }
        if span.start >= span.end {
            return Err(PlaybackError::InvalidSpan);
        }
        let first = self.watched.partition_point(|r| r.end < span.start);
        let last = self.watched.partition_point(|r| r.start <= span.end);
        if first < last {
            span.start = span.start.min(self.watched[first].start);
            span.end = span.end.max(self.watched[last - 1].end);
        }
        self.watched.splice(first..last, [span]);
        let excess = self.watched.len().saturating_sub(SPANS);
        self.watched.drain(..excess);
        Ok(())
    }
    /// The player's clock may run ahead of its picture, so the last part of what counts as
    /// watched can be withheld until later playback has covered it. Only moves forward within
    /// an epoch, and never makes anything public that is not watched.
    pub fn release(&mut self, scope: &Scope, until: MediaMs) -> Result<(), PlaybackError> {
        if scope != &self.scope {
            return Err(PlaybackError::Stale);
        }
        self.released = Some(self.released.map_or(until, |t| t.max(until)));
        Ok(())
    }
    pub fn released(&self) -> Option<MediaMs> {
        self.released
    }

    pub fn seek(&mut self, next: Epoch) -> Result<(), PlaybackError> {
        if next <= self.scope.epoch {
            return Err(PlaybackError::Stale);
        }
        self.scope.epoch = next;
        self.watched.clear();
        self.released = self.released.map(|_| MediaMs(0));
        self.reset_progress();
        Ok(())
    }

    pub fn restart_analysis(&mut self, next: Generation) -> Result<(), PlaybackError> {
        if next <= self.scope.generation {
            return Err(PlaybackError::Stale);
        }
        self.scope.generation = next;
        self.reset_progress();
        Ok(())
    }

    fn reset_progress(&mut self) {
        self.video = Progress::Pending;
        self.audio = Progress::Pending;
    }

    pub fn progress(&self, track: Track) -> Progress {
        match track {
            Track::Video => self.video,
            Track::Audio => self.audio,
        }
    }

    /// Through is a positive assertion of completed analysis, including verified silence.
    pub fn report(
        &mut self,
        scope: &Scope,
        track: Track,
        next: Progress,
    ) -> Result<(), PlaybackError> {
        if scope != &self.scope {
            return Err(PlaybackError::Stale);
        }
        let current = match track {
            Track::Video => &mut self.video,
            Track::Audio => &mut self.audio,
        };
        match (*current, next) {
            (Progress::Failed, _) => return Err(PlaybackError::Failed),
            (_, Progress::Split { settled, examined }) if settled > examined => {
                return Err(PlaybackError::InvalidSpan);
            }
            _ => {}
        }
        if let (Some(old), next) = (current.marks(), next)
            && next != Progress::Failed
            && next
                .marks()
                .is_none_or(|new| new.0 < old.0 || new.1 < old.1)
        {
            return Err(PlaybackError::Regression);
        }
        *current = next;
        Ok(())
    }

    /// Pure gate. Delivery rechecks it against its own event history at dispatch.
    pub fn allows(&self, event: &Event, state: Delivery) -> bool {
        let d = event.dependency;
        state == Delivery::Pending
            && event.scope == self.scope
            && event.complete
            && d.valid()
            && match &event.content {
                Content::Frame { .. } => true,
                Content::Speech { text, provisional } => !provisional && !text.trim().is_empty(),
            }
            && self.released.is_none_or(|t| d.required_until <= t)
            // All input of this event is examined, and nothing can still appear before its end.
            // Whether a later event is unfinished does not matter.
            && self
                .progress(event.track())
                .marks()
                .is_some_and(|(settled, examined)| {
                    settled >= d.end && examined >= d.required_until
                })
            && self
                .watched
                .iter()
                .any(|r| r.start <= d.from && r.end >= d.required_until)
    }
}
