// SPDX-License-Identifier: GPL-3.0-only

//! Texts raised outside the window: a key plus its values, worded by the
//! window's `Texts` global in the selected language.

use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use crate::notifications::{Banner, PendingBanner};
use crate::picker::{DialogRequest, DialogWords};
use crate::{AppWindow, ButtonTexts, ParamTexts, Texts};

macro_rules! text_keys {
    ($($key:ident),+ $(,)?) => {
        /// The closed set of texts; each variant's name is its key in `Texts`.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum TextKey {
            $($key),+
        }

        impl TextKey {
            pub const ALL: &[TextKey] = &[$(TextKey::$key),+];
        }
    };
}

text_keys![
    Plain,
    SourceSave,
    SourceImport,
    SourceStartup,
    CrashReports,
    SetupFailed,
    AlignmentFailed,
    FusionFailed,
    FusingFailed,
    DevelopingFailed,
    PreparingFailed,
    WritingFailed,
    SaveFailed,
    FrameUnreadable,
    RunNotStarted,
    StoppedWhileAlignment,
    StoppedWhileFusing,
    StoppedWhileDeveloping,
    StoppedWhilePreparing,
    StoppedWhileWriting,
    WorkingFolderDiskFull,
    FramesNotAligned,
    NoImagesToAdd,
    CannotMixRawJpeg,
    CannotMixRawTiff,
    CannotMixJpegTiff,
    CannotMixRawJpegTiff,
    SwitchToStacking,
    AddingWaitsForRun,
    StillCheckingImages,
    PreviewFrameNotAligned,
    PreviewShowsUnaligned,
    PreviewSlower,
    GraphicsCardStopped,
    PreviewNotUpdated,
    GraphicsOutOfMemory,
    LowDiskSpace,
    LowDiskSpaceDetail,
    MemoryLimitTooSmall,
    MemoryLimitAdvice,
    FramesNotReopened,
    FramesNotReopenedCause,
    FramesNotUsed,
    Rejected,
    RejectedMany,
    RejectedOlder,
    RejectedManyOlder,
    RejectedNoTime,
    RejectedNoTimeMany,
    RejectedNoTimeOlder,
    RejectedNoTimeManyOlder,
    CaptureFailed,
    CaptureFinished,
    OpenedAsProjects,
    SplitHowToMerge,
    ImagesSkipped,
    SubfoldersSkipped,
    BrightnessNotMatched,
    BrightnessFrame,
    ProcessingNotice,
    CouldNotSave,
    UpdateAvailable,
    CrashReportsUnavailable,
    CrashReportsUnreadable,
    LastSessionCrashed,
    StoppedUnexpectedly,
    RefusedNoFrames,
    RefusedFolder,
    RefusedProject,
    RefusedNotOneStack,
    RefusedFrames,
    NoReadableFrames,
    NotAStackOrProject,
    SeveralFolders,
    MixedRawJpeg,
    MixedRawTiff,
    MixedJpegTiff,
    MixedRawJpegTiff,
    ProjectNotAProject,
    ProjectIncomplete,
    ProjectIo,
    ProjectDamaged,
    FrameBigTiff,
    FrameLayout,
    FrameNotTiff,
    FrameIo,
    FrameDamaged,
    ShortcutsNotToml,
    ShortcutsUnreadable,
    ShortcutsUnknownTrigger,
    ShortcutsUnknownAction,
    ShortcutsDuplicate,
    ShortcutsNotSaved,
    DefaultShortcuts,
    ShortcutsChanged,
    PaneCheckpointSourcesUnavailable,
    PaneCheckpointUnavailable,
    PaneFrameUnavailable,
    PaneCheckpointNamed,
    ExportNotSaved,
    ExportTooLarge,
    ExportExtraChannels,
    ExportDngNeedsRaw,
    ExportDngColour,
    ExportSettingsInvalid,
    ExportFailed,
    DivergenceOne,
    DivergenceSeveral,
    DivergenceMany,
    CapCtrl,
    CapShift,
    CapAlt,
    CapSpace,
    CapEsc,
    CapWheel,
    CapClick,
    CapDrag,
    CapMiddleClick,
    CapMiddleDrag,
    CapRightClick,
    CapRightDrag,
    CapOtherClick,
    CapOtherDrag,
    FunctionBrush,
    FunctionPipette,
    FunctionHeadingRetouch,
    FunctionPipetteHowTo,
    FunctionNeedsStack,
    FunctionSearchNoMatch,
    FunctionSearchPinned,
    OverlayDepth,
    OverlayFocusPeaking,
    ActionZoomAtCursor,
    ActionStepSourceFrame,
    ActionPanHorizontal,
    ActionPan,
    ActionBrushSize,
    ActionBrushSoftness,
    ActionUndo,
    ActionRedo,
    ActionPickSourceUnderPointer,
    ActionPaint,
    ActionBrushModeNormal,
    ActionBrushModeLighten,
    ActionBrushModeDarken,
    ActionBrushModeDetail,
    ActionToggleBrushPreview,
    ActionOpenFunctionSearch,
    ActionJogBack,
    ActionJogForward,
    ActionJogBackFine,
    ActionJogForwardFine,
    ActionStopMotion,
    ActionToggleOverlay,
    ActionCycleOverlayMode,
    ShortcutAreaGeneral,
    ShortcutAreaStacking,
    ShortcutAreaEditor,
    ShortcutAreaLive,
    ShortcutNewProject,
    ShortcutOpenProject,
    SaveProject,
    ShortcutCloseProject,
    ShortcutClosePanel,
    ShortcutSpaceRefused,
    ShortcutKeyRefused,
    ShortcutTaken,
    ShortcutNoSettingsFolder,
    SaveStateFirst,
    SaveEditsFirst,
    QuitWithoutSavingTitle,
    ClosingProject,
    FusingProject,
    RestoringCheckpoint,
    QuittingApp,
    UnsavedStrokes,
    UnsavedCheckpoints,
    CheckpointsToDelete,
    StrokesWillBeLost,
    StrokesNotSaved,
    ProjectsUnsaved,
    SaveAndClose,
    CloseAnyway,
    SaveAndFuse,
    FuseAnyway,
    SaveFirstThenRestore,
    DiscardAndRestore,
    SaveAllAndQuit,
    QuitWithoutSaving,
    AddFramesTitle,
    ReorderTitle,
    SortByNameTitle,
    SortByTimeTitle,
    RemoveTitle,
    AddConfirm,
    MoveConfirm,
    SortConfirm,
    RemoveConfirm,
    CheckpointsStay,
    ReplaceImagesTitle,
    NamesAndMore,
    NewImagesAdded,
    Replace,
    KeepExisting,
    ExcludeInstead,
    NewProjectInstead,
    MergeRefusedTitle,
    MergeOnlyOpen,
    MergeWaitsForSave,
    MergeAlreadyModified,
    MergeTitle,
    MergeSide,
    MergeSideSpan,
    MergeBody,
    ProjectCouldNotOpen,
    NotProjectFramesTitle,
    LocateChanged,
    LocateMissing,
    FrameMissingTitle,
    FrameMissingBody,
    CantStartFusing,
    PreviewsUseMemory,
    RefusalCancel,
    RefusalChooseFolder,
    FindFrames,
    RefusalClose,
    RefusalOk,
    SourcesMissingBody,
    MismatchBody,
    StacksNone,
    StacksEqual,
    StacksUnequal,
    PhaseDeveloping,
    PhasePreparing,
    PhaseAligning,
    PhaseFusing,
    PhaseFinishing,
    RunPaused,
    RunCancelling,
    RunFailed,
    RunFusedAt,
    RunQueued,
    StepOf,
    StepReused,
    StepPercent,
    LineDeveloping,
    LineDevelopingStep,
    LinePreparing,
    LinePreparingStep,
    LineAligningStep,
    LineAligningReused,
    LineFusing,
    LineFusingPercent,
    LineFinishing,
    CardStoppedDeveloping,
    CardStoppedPreparing,
    CardStoppedAligning,
    CardStoppedFusing,
    CardStoppedFinishing,
    CardFailedSettingUp,
    CardFailedAligning,
    CardFailedFusing,
    CardFailedDeveloping,
    CardFailedPreparing,
    CardFailedWriting,
    CardStackingFailed,
    CardCancelled,
    CardSourcesMissing,
    CardFramesMissing,
    CardNotAProject,
    CardRunAgain,
    CardNothingSaved,
    CardNoStackImages,
    GalleryOpenProjects,
    GalleryProjects,
    GalleryNotOpened,
    CardFrames,
    CardNoCheckpoint,
    CardCheckpoints,
    DayToday,
    DayYesterday,
    RetouchOn,
    CheckpointInUse,
    ExportUnsavedResult,
    ExportRetouchOn,
    ExportUnsavedEdits,
    UpdateChecking,
    UpdateUpToDate,
    UpdateNewer,
    UpdateNewerSkipped,
    UpdateCheckFailed,
    SettingsFolderNotCreated,
    SettingsUnreadable,
    SettingsNotToml,
    StorageRefused,
    CacheCleared,
    CacheNotCleared,
    WorkingFolderUnavailable,
    WorkingFolderUnavailableDetail,
    OldFilesNotDeleted,
    OldFilesNotDeletedDetail,
    WorkingFolderNotAbsolute,
    WorkingFolderNotWritable,
    WorkingFolderInsideCurrent,
    WorkingFolderPendingKeep,
    WorkingFolderPendingDelete,
    WorkingFolderChangeBody,
    WorkingFolderHoldsFiles,
    WorkingFolderFreeSpace,
    LogFolderUnavailable,
    LogFolderUnavailableDetail,
    LogFolderUnavailableNowhere,
    CrashFolderUnavailable,
    CrashFolderUnavailableDetail,
    CrashFolderUnavailableNowhere,
    SettingsNotMoved,
    SettingsNotMovedDetail,
    SettingsNotFound,
    SettingsNotFoundDetail,
    LogFolderPendingKeep,
    LogFolderPendingDelete,
    CrashFolderPendingKeep,
    CrashFolderPendingDelete,
    SettingsPendingMove,
    SettingsPendingUse,
    LogFolderChangeBody,
    CrashFolderChangeBody,
    SettingsMoveBody,
    SettingsExistingBody,
    CrashFolderUnsent,
    ManifestCollecting,
    ManifestNothing,
    ManifestPrivateData,
    SupportFileCreate,
    SupportFileReplaces,
    SupportFileWriting,
    SupportFileSaved,
    SupportFileNotSaved,
    BackendGpu,
    BackendGpuAdapter,
    BackendCpu,
    BackendCpuOff,
    BackendCpuLost,
    BackendCpuAlgorithm,
    BackendCpuFaster,
    BackendCpuNoGpu,
    VramNotProbed,
    VramUnavailable,
    MemoryMaxPossible,
    VramAfterRestart,
    ExportFormatSettings,
    ExportDngNote,
    CalculatorDepthOfField,
    CalculatorStep,
    Frames,
    RigEditorFrames,
    CalculatorDuration,
    AnalyticsProposedRange,
    AnalyticsPair,
    AnalyticsImage,
    AnalyticsNoSharpAreas,
    AnalyticsTooFew,
    AnalyticsGap,
    AnalyticsOverlap,
    DialogChooseFolder,
    DialogOpenProject,
    DialogExportImage,
    DialogAddFrames,
    DialogOpenImages,
    FilterProject,
    FilterFormatImage,
    FilterAllImages,
    FilterTiff,
    FilterJpeg,
    FilterRaw,
    BarTitleFrame,
    BarTitleComposite,
    LoadingCaption,
    SavingCaption,
    PaneComposite,
    PaneAligned,
    StageCardPreparing,
    StageCardAligned,
    OpticsObjectiveValue,
    RigNone,
    RigNotConnected,
    RigConnecting,
    RigConnected,
    RigConnect,
    StepConnect,
    RigDisconnect,
    CauseNotInVersion,
    CauseDeviceNotFound,
    CauseDeviceNotResponding,
    CauseRailDidNotMove,
    CauseTriggerFailed,
    CauseNoFrameArrived,
    CauseNotSupported,
    CauseDriverError,
    CauseStopped,
    CauseCouldNotConnect,
    CauseDriverNotConfirmed,
    StartNotInVersion,
    StartDeviceNotFound,
    StartDeviceNotResponding,
    StartRailDidNotMove,
    StartTriggerFailed,
    StartNoFrameArrived,
    StartNotSupported,
    StartDriverError,
    StartStopped,
    StartCouldNotConnect,
    StartDriverNotConfirmed,
    StartCloseCalculator,
    StartChooseRig,
    StartConnectRig,
    StartSetRange,
    StartWaitFindRange,
    StartWaitRail,
    StartOutsideTravel,
    StartWaitFuse,
    OutputFolderUnset,
    OutputFolderRelative,
    OutputFolderThroughFile,
    ImagesFramePosition,
    ImagesResultsHeading,
    ImagesStrokes,
    ImagesExcluded,
    BadgeBase,
    BadgeFusion,
    BadgeUnsaved,
    PaneCheckpoint,
    Frame,
    StepFrame,
    ImagesHidden,
    HiddenFrames,
    HiddenAlignment,
    HiddenCrop,
    HiddenSize,
    HiddenFramesCounted,
    HiddenAlignmentCounted,
    HiddenCropCounted,
    HiddenSizeCounted,
    StepRailInfo,
    StepMove,
    StepPositionCheck,
    Trigger,
    StepReturn,
    RailMissed,
    StepSkipped,
    StepSkippedNoFrames,
    FrameArrived,
    FrameArrivedTimeNotSaved,
    TestPassed,
    TestPassedFrameUnchecked,
    TestStopped,
    FailedAtConnect,
    FailedAtRailInfo,
    FailedAtMove,
    FailedAtPositionCheck,
    FailedAtTrigger,
    FailedAtFrame,
    FailedAtReturn,
    FailedAt,
    TestTriggerCannotFire,
    TestBackendNotAvailable,
    TestAxisDidNotMove,
    TestCapabilityMissing,
    TestDriverProtocolError,
    SearchSeveralRails,
    SearchStopped,
    SearchNoRailSwitchOn,
    SearchNoRailPlugIn,
    SearchNoBluetooth,
    SearchFailed,
    SearchNoDevice,
    DeviceLocked,
    DeviceWait,
    DeviceAutomatic,
    DeviceAutomaticValue,
    DeviceChoiceAutomatic,
    DeviceChoiceAutomaticDetail,
    RigOwnPart,
    RigKindProcess,
    RigKindFolder,
    Rail,
    ProfileNameMissing,
    RailMissing,
    ValueMissing,
    RigHeadingMovement,
    RigHeadingCamera,
    RigHeadingTrigger,
    RigHeadingProcessTrigger,
    ProfileNameUsed,
    ProfileNameInvalid,
    NoProfileFolder,
    CaptureRunning,
    SaveRefusedName,
    SaveRefusedChanges,
    RigChooseRail,
    RigSameAsTrigger,
    RigTriggerHint,
    RigFramesHint,
    RigNewProfile,
    RigEditProfile,
    FindNeedsFrames,
    ResumeFolderHoldsRun,
    ResumeNothing,
    ResumePlanDiffers,
    LiveStackTitle,
    LiveReady,
    LiveNotReady,
    LiveCapturing,
    LiveChecking,
    LiveShot,
    LiveReshootShot,
    LivePositionShot,
    LivePositionReshootShot,
    LiveFrame,
    LivePositionFrame,
    Reshoot,
    Turntable,
    LiveLastRun,
    LiveStackAt,
    LiveFramesKept,
    LiveResumeNote,
    LiveNothingReshot,
    LiveShotsDone,
    LiveGapsFound,
    LiveGapsRemain,
    LiveGapTooNarrow,
    LivePassGaps,
    LivePassMissing,
    LivePassGapsMissing,
    LivePassReshot,
    LivePassNothingToShoot,
    LiveNoGaps,
    LiveAllFrames,
    LiveGapsClosed,
    LiveGapsRemainAfter,
    LiveAfterPasses,
    LivePositionsMissing,
    LiveGapsRemainMissing,
    LiveStillMissing,
    ResumeListRun,
    LiveStackHeading,
    LiveStackCompleted,
    LiveStackGapsReported,
    LiveStackGapsRemain,
    LiveStackGapsMissing,
    LiveStackNoGaps,
    LiveStackGapsClosed,
    LiveStackAllFrames,
    LiveStackFramesMissing,
    LiveShotName,
    LiveNotAligned,
    LiveNoFrameArrived,
    LivePass,
    LiveGapSpan,
    LiveGapFrames,
    LiveGapFrameRange,
    SweepMeasuring,
    SweepSearching,
    SweepSubjectPositions,
    SweepNoSubject,
    SweepSubjectPastSpan,
    TravelUnknown,
    TravelSpan,
    TurntableOutOfTravel,
    TurntableStepBelowMinimum,
    TurntableZeroStep,
    TravelJogBack,
    TravelJogForward,
    TravelGoToStart,
    TravelGoToEnd,
    JogStopping,
    JogMovingBack,
    JogMovingForward,
    JogMovingToStart,
    JogMovingToEnd,
    JogCoarse,
    JogFine,
    JogStepRaised,
    JogLeavesTravel,
    PlanStartEmpty,
    PlanStartInvalid,
    PlanEndEmpty,
    PlanEndInvalid,
    PlanStepEmpty,
    PlanStepInvalid,
    PlanOutsideTravel,
    SummaryRange,
    SummaryPasses,
    ProvenanceCounted,
    NoPreview,
    RailTravelUnknown,
    CreatedAtStart,
    JogSearchingSwept,
    SettingsPrepare,
    SettingsAlign,
    SettingsFuse,
    SettingsFinish,
    SettingsMethod,
    AllowedRange,
    ViolationOutOfRange,
    ViolationUnknownVariant,
    ViolationTypeMismatch,
    ViolationUnknownKey,
    ViolationNotFinite,
    NotANumber,
    NotTrueOrFalse,
    CannotSetAutomatically,
    FieldRefused,
    ExportSaved,
    PaneMethodTime,
];

/// One text to word: the key, the values its placeholders take and the count
/// its plural form follows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Text {
    pub key: TextKey,
    pub values: Vec<String>,
    pub count: i32,
    /// The values [`render`] looks up, by their position in `values`.
    pub(crate) lookups: Vec<(usize, Lookup)>,
}

/// What [`render`] puts in place of one value. The pushed value stands where
/// the lookup has no entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Lookup {
    Label { schema: String, id: String },
    Method(String),
    Text(Box<Text>),
}

impl Text {
    pub fn new(key: TextKey) -> Self {
        Text {
            key,
            values: Vec::new(),
            count: 0,
            lookups: Vec::new(),
        }
    }

    /// A text shown exactly as it is: a name, a time, or words that are never
    /// translated.
    pub fn plain(words: impl Into<String>) -> Self {
        Text::new(TextKey::Plain).value(words)
    }

    /// Appends the value of the next placeholder.
    pub fn value(mut self, value: impl Into<String>) -> Self {
        self.values.push(value.into());
        self
    }

    pub fn count(mut self, count: usize) -> Self {
        self.count = i32::try_from(count).unwrap_or(i32::MAX);
        self
    }

    /// The label of parameter `id` of `schema` as the next value.
    pub fn param(
        self,
        schema: impl Into<String>,
        id: impl Into<String>,
        english: impl Into<String>,
    ) -> Self {
        let lookup = Lookup::Label {
            schema: schema.into(),
            id: id.into(),
        };
        self.looked_up(lookup, english)
    }

    /// The name of the algorithm `id` as the next value.
    pub fn method(self, id: impl Into<String>, english: impl Into<String>) -> Self {
        self.looked_up(Lookup::Method(id.into()), english)
    }

    /// Another worded text as the next value.
    pub fn text(self, inner: Text) -> Self {
        self.looked_up(Lookup::Text(Box::new(inner)), "")
    }

    fn looked_up(mut self, lookup: Lookup, english: impl Into<String>) -> Self {
        self.lookups.push((self.values.len(), lookup));
        self.value(english)
    }
}

/// `text` in the selected language.
pub fn render(app: &AppWindow, text: &Text) -> String {
    let mut values: Vec<SharedString> = text.values.iter().map(|v| v.as_str().into()).collect();
    for (at, lookup) in &text.lookups {
        values[*at] = match lookup {
            Lookup::Label { schema, id } => param_label(app, schema, id, &values[*at]),
            Lookup::Method(id) => method_name(app, id, &values[*at]),
            Lookup::Text(inner) => render(app, inner).into(),
        };
    }
    app.global::<Texts>()
        .invoke_text(
            format!("{:?}", text.key).into(),
            ModelRc::new(VecModel::from(values)),
            text.count,
        )
        .into()
}

/// The tooltip of the dialog button labelled `key`; empty without a button.
pub(crate) fn button_tooltip(app: &AppWindow, key: Option<TextKey>) -> SharedString {
    key.map(|key| {
        app.global::<ButtonTexts>()
            .invoke_tooltip(format!("{key:?}").into())
    })
    .unwrap_or_default()
}

/// The label of parameter `id` of `schema` in the selected language, `english`
/// where the lookup has no entry.
pub(crate) fn param_label(app: &AppWindow, schema: &str, id: &str, english: &str) -> SharedString {
    app.global::<ParamTexts>()
        .invoke_label(schema.into(), id.into(), english.into())
}

/// The help sentence of parameter `id` of `schema`, like [`param_label`].
pub(crate) fn param_help(app: &AppWindow, schema: &str, id: &str, english: &str) -> SharedString {
    app.global::<ParamTexts>()
        .invoke_help(schema.into(), id.into(), english.into())
}

/// The label of the choice `variant` of parameter `id`, like [`param_label`].
pub(crate) fn choice_label(
    app: &AppWindow,
    schema: &str,
    id: &str,
    variant: &str,
    english: &str,
) -> SharedString {
    app.global::<ParamTexts>().invoke_choice(
        schema.into(),
        id.into(),
        variant.into(),
        english.into(),
    )
}

/// The name of the algorithm `id`, like [`param_label`].
pub(crate) fn method_name(app: &AppWindow, id: &str, english: &str) -> SharedString {
    app.global::<ParamTexts>()
        .invoke_method(id.into(), english.into())
}

/// The parts of a context line, worded and joined by ` · `.
pub fn render_line(app: &AppWindow, parts: &[Text]) -> String {
    parts
        .iter()
        .map(|part| render(app, part))
        .collect::<Vec<_>>()
        .join(" · ")
}

/// The counted phrases of a question's body, worded, joined by `, ` and
/// closed with a full stop.
pub(crate) fn render_phrases(app: &AppWindow, phrases: &[Text]) -> String {
    let words: Vec<String> = phrases.iter().map(|phrase| render(app, phrase)).collect();
    format!("{}.", words.join(", "))
}

/// `banner` in the selected language. Call it on the window thread: the
/// language is selected per thread.
pub fn render_banner(app: &AppWindow, banner: &PendingBanner) -> Banner {
    Banner {
        title: render(app, &banner.title),
        body: render_line(app, &banner.context),
    }
}

/// `request`'s title and filter names in the selected language. Call it on the
/// window thread: the dialog's own thread has no language selected.
pub fn render_dialog(app: &AppWindow, request: &DialogRequest) -> DialogWords {
    let (title, filters) = request.texts();
    DialogWords {
        title: render(app, &title),
        filters: filters.iter().map(|name| render(app, name)).collect(),
    }
}

/// `text` as the test window words it: English unless this thread has selected
/// another language.
#[cfg(any(test, feature = "test-hooks"))]
pub fn english(text: &Text) -> String {
    crate::window_language::init_test_window();
    let app = AppWindow::new().expect("the testing backend creates a window");
    render(&app, text)
}

/// The parts of a context line as the test window words them, like
/// [`english`].
#[cfg(any(test, feature = "test-hooks"))]
pub fn english_line(parts: &[Text]) -> String {
    crate::window_language::init_test_window();
    let app = AppWindow::new().expect("the testing backend creates a window");
    render_line(&app, parts)
}

/// A question's body as the test window words it, like [`english`].
#[cfg(any(test, feature = "test-hooks"))]
pub fn english_phrases(phrases: &[Text]) -> String {
    crate::window_language::init_test_window();
    let app = AppWindow::new().expect("the testing backend creates a window");
    render_phrases(&app, phrases)
}
