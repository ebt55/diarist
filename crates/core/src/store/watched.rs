//! A store for tests that says before every write what it is about to do,
//! and if asked before every read.

use super::*;

type Before<'a> = Box<dyn Fn(&'static str) -> StoreResult<()> + Send + Sync + 'a>;

/// Passes everything on to another store. Before each write `before` gets the
/// name of the method: it can look, do something itself, or refuse the write
/// with an error, as a full disk does. A new method belongs to one of the two
/// kinds below.
pub(crate) struct Watched<'a> {
    store: &'a dyn RunStore,
    before: Before<'a>,
    before_read: Before<'a>,
    /// Instead of what a switch expects.
    expect: Option<Expect>,
}

impl<'a> Watched<'a> {
    pub fn new(
        store: &'a dyn RunStore,
        before: impl Fn(&'static str) -> StoreResult<()> + Send + Sync + 'a,
    ) -> Self {
        Self {
            store,
            before: Box::new(before),
            before_read: Box::new(|_| Ok(())),
            expect: None,
        }
    }

    /// `before` gets the name of every read, and of no write.
    pub fn reads(
        store: &'a dyn RunStore,
        before: impl Fn(&'static str) -> StoreResult<()> + Send + Sync + 'a,
    ) -> Self {
        Self {
            before_read: Box::new(before),
            ..Self::new(store, |_| Ok(()))
        }
    }

    /// No switch finds what it expects, so what is finished has to wait.
    pub fn refusing(store: &'a dyn RunStore) -> Self {
        Self {
            expect: Some(Expect::Run(RunId(-1))),
            ..Self::new(store, |_| Ok(()))
        }
    }
}

macro_rules! reads {
    ($(fn $name:ident($($arg:ident: $ty:ty),*) -> $ret:ty;)*) => {
        $(fn $name(&self, $($arg: $ty),*) -> StoreResult<$ret> {
            (self.before_read)(stringify!($name))?;
            self.store.$name($($arg),*)
        })*
    };
}
macro_rules! writes {
    ($(fn $name:ident($($arg:ident: $ty:ty),*) -> $ret:ty;)*) => {
        $(fn $name(&self, $($arg: $ty),*) -> StoreResult<$ret> {
            (self.before)(stringify!($name))?;
            self.store.$name($($arg),*)
        })*
    };
}

impl Store for Watched<'_> {
    reads! {
        fn list_meetings() -> Vec<MeetingSummary>;
        fn get_meeting(id: MeetingId) -> MeetingDetail;
        fn get_segments(id: MeetingId, offset: u32, limit: u32) -> Vec<SegmentView>;
        fn get_words(id: MeetingId, from_ms: i64, to_ms: i64) -> Vec<Word>;
        fn search(query: &str, limit: u32) -> Vec<SearchHit>;
        fn list_audio_tracks(id: MeetingId) -> Vec<AudioTrack>;
        fn playback_track(id: MeetingId) -> Option<AudioTrack>;
        fn get_settings() -> Settings;
        fn list_model_files() -> Vec<ModelFile>;
    }
    writes! {
        fn set_current_run(meeting: MeetingId, run: RunId) -> ();
        fn rename_speaker(id: SpeakerId, name: &str, anchor: Option<SegmentId>) -> ();
        fn rename_speaker_at(id: SpeakerId, name: &str, start_ms: i64, end_ms: i64) -> ();
        fn set_speaker_color(id: SpeakerId, color: &str) -> ();
        fn merge_speakers(from: SpeakerId, into: SpeakerId) -> ();
        fn unmerge_speaker(id: SpeakerId) -> ();
        fn mark_reviewed(id: SpeakerId) -> ();
        fn reassign_segment(segment: SegmentId, to: SpeakerId) -> ();
        fn split_segment(segment: SegmentId, at_word: WordId) -> SegmentId;
        fn set_meeting_title(id: MeetingId, title: &str) -> ();
        fn set_audio_keep(id: MeetingId, keep: bool) -> ();
        fn delete_meeting(id: MeetingId) -> ();
        fn set_setting(key: &str, value: &str) -> ();
        fn remove_setting(key: &str) -> ();
        fn sync_model_files(found: &[ScannedModelFile], now_ms: i64) -> Vec<ModelFile>;
        fn create_meeting(new: NewMeeting) -> Meeting;
        fn set_meeting_status(id: MeetingId, status: MeetingStatus) -> ();
        fn finish_meeting(id: MeetingId, ended_at: i64, duration_ms: i64) -> ();
        fn add_audio_track(track: NewAudioTrack) -> AudioTrack;
        fn create_run(meeting: MeetingId, kind: RunKind, info: serde_json::Value) -> TranscriptRun;
        fn insert_transcript(run: RunId, transcript: &NewTranscript) -> ();
        fn finish_run(run: RunId, status: RunStatus) -> ();
    }
}

impl RunStore for Watched<'_> {
    reads! {
        fn get_run(run: RunId) -> TranscriptRun;
        fn list_runs(meeting: MeetingId) -> Vec<TranscriptRun>;
        fn run_speakers(run: RunId) -> Vec<Speaker>;
        fn heard(run: RunId) -> Base;
        fn edit_runs(run: RunId) -> Vec<EditRun>;
        fn pending_run(meeting: MeetingId) -> Option<RunId>;
        fn needed_as_evidence(run: RunId) -> bool;
        fn run_segments(run: RunId) -> Vec<Segment>;
        fn run_words(run: RunId) -> Vec<Word>;
        fn line_words(run: RunId, from_seq: i64, to_seq: i64) -> Vec<Word>;
        fn transcript_page(meeting: MeetingId, offset: u32, limit: u32) -> TranscriptPage;
        fn transcript_words(meeting: MeetingId, from_seq: i64, to_seq: i64) -> TranscriptWords;
        fn original_words(meeting: MeetingId) -> OriginalWords;
        fn all_speakers(meeting: MeetingId) -> Vec<SpeakerView>;
        fn review(meeting: MeetingId) -> ReviewList;
        fn list_live_utterances(run: RunId) -> Vec<LiveUtterance>;
        fn echo_dropped(run: RunId) -> Option<Vec<EchoDroppedWord>>;
        fn clock_anchors(meeting: MeetingId, channel: Channel) -> Vec<ClockAnchor>;
        fn meeting_id_by_uid(uid: &str) -> Option<MeetingId>;
        fn backup(dest: &Path) -> ();
    }
    writes! {
        fn delete_run(run: RunId) -> ();
        fn set_run_origin(run: RunId, operation: Operation, parent: Option<RunId>) -> ();
        fn give_person(meeting: MeetingId, person: i64, to: SpeakerId) -> ();
        fn dismiss_person(meeting: MeetingId, person: i64) -> ();
        fn correct(at: &ShownAt, change: &Correction) -> Corrected;
        fn append_live_utterance(run: RunId, ch: Channel, utt: u32, rev: u32, w: &[EngineWord])
            -> i64;
        fn materialise_live_run_except(run: RunId, opts: &SegmentOptions,
            skip: &dyn Fn(&LiveUtterance, usize) -> bool) -> ();
        fn set_echo_dropped(run: RunId, words: &[EchoDroppedWord]) -> ();
        fn live_speaker(run: RunId, channel: Channel, engine_label: &str) -> Speaker;
        fn delete_audio_track(track: TrackId) -> ();
        fn set_run_engine_info(run: RunId, engine_info: serde_json::Value) -> ();
        fn add_clock_anchors(anchors: &[ClockAnchor]) -> ();
        fn flush() -> ();
    }

    fn activate(&self, m: MeetingId, run: RunId, expect: Expect) -> StoreResult<Activation> {
        (self.before)("activate")?;
        self.store.activate(m, run, self.expect.unwrap_or(expect))
    }

    fn complete_run(&self, m: MeetingId, run: RunId, expect: Expect) -> StoreResult<Completion> {
        (self.before)("complete_run")?;
        self.store
            .complete_run(m, run, self.expect.unwrap_or(expect))
    }
}
