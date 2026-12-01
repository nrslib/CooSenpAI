export type ProviderName = "codex" | "claude" | "opencode";
export interface WorkAllowedRoot { readonly path: string; readonly read: boolean; readonly write: boolean }
export interface WorkConfig { readonly approvalMode: "manual" | "auto"; readonly allowedRoots: readonly WorkAllowedRoot[]; readonly proactiveOffersEnabled: boolean }
export interface WorkConfigPatch { readonly approvalMode?: "manual" | "auto"; readonly allowedRoots?: readonly WorkAllowedRoot[]; readonly proactiveOffersEnabled?: boolean }
export interface WorkProposal { readonly kind: "investigate" | "work"; readonly cwd: string; readonly summary: string }
export interface WorkOffer {
  readonly id: string;
  readonly conversationGeneration: number;
  readonly userEpoch: number;
  readonly observationIds: readonly string[];
  readonly turnId: string;
  readonly entryId: string;
  readonly proposal: WorkProposal;
  readonly fingerprint: string;
  readonly status: "proposed" | "accepted" | "declined" | "ignored" | "invalidated";
  readonly acceptedInputId?: string | null;
  readonly acceptanceEnqueuePending: boolean;
}
export type WorkOfferAction = "accept" | "decline";
export interface WorkOfferInput { readonly offerId: string; readonly operationGeneration: number; readonly action: WorkOfferAction }
export interface WorkOfferProjection { readonly revision: number; readonly offer?: WorkOffer | null; readonly operationGeneration: number; readonly busy: boolean; readonly error?: string | null }
export type LicenseDocument = "license" | "eula" | "eula-en" | "third-party-notices" | "cc-by-4.0" | "wespeaker-apache-2.0";
export type NotificationPriority = "none" | "info" | "warning" | "critical";
export type BubbleDisplaySelection = "main" | "cursor" | "front" | "all" | `display:${string}`;
export interface PersonaOption { readonly id: string; readonly displayName: string; readonly builtin: boolean }
export interface ProviderModelOptions { readonly provider: ProviderName; readonly defaultModel: string; readonly candidates: readonly string[]; readonly efforts: readonly string[]; readonly modelEfforts: Readonly<Record<string, readonly string[]>>; readonly fastMode: boolean }
export interface ModelCatalogProvider {
  readonly provider: ProviderName;
  readonly defaultModel: string;
  readonly candidates: readonly string[];
  readonly history: readonly string[];
  readonly efforts: readonly string[];
  readonly modelEfforts: Readonly<Record<string, readonly string[]>>;
}
export interface CompanionModelCatalog {
  readonly providers: readonly ModelCatalogProvider[];
  readonly opencodeError?: string;
}
export interface ProviderApiKeyStatus { readonly codex: boolean; readonly claude: boolean; readonly opencode: boolean }

export interface JudgeDecision {
  readonly sequence: number;
  readonly occurredAt: string;
  readonly inputId: string;
  readonly novelty: number | null;
  readonly relevance: number | null;
  readonly action: "notify" | "hold" | "silence";
  readonly readiness: string;
  readonly mode: "shadow" | "follow" | "pass-through";
  readonly holdReason?: string;
  readonly fallbackReason?: string;
}

export interface CooSenpaiConfig {
  readonly work: WorkConfig;
  readonly configVersion: number;
  readonly revision: number;
  readonly app: { readonly launchAtLogin: boolean; readonly checkForUpdates: boolean };
  readonly watch: {
    readonly enabled: boolean;
    readonly fullscreen: boolean;
    readonly focusElement: boolean;
    readonly apps: readonly WatchAppConfig[];
    readonly sendDebounceMs: number;
    readonly framesPerSend: number;
    readonly appWindowLimit: number;
    readonly downscaleWidth: number;
    readonly triggers: {
      readonly typingPauseMs: number;
      readonly activeThresholdMs: number;
      readonly appSwitch: boolean;
      readonly appSwitchSettleMs: number;
      readonly maxIntervalMs: number;
      readonly minSpacingMs: number;
      readonly pollMs: number;
    };
    readonly battery: { readonly enabled: boolean; readonly multiplier: number };
    readonly ocrGate: { readonly enabled: boolean; readonly level: "fast" | "accurate"; readonly timeoutMs: number; readonly executable?: string | null };
  };
  readonly capture: { readonly allowlist: { readonly enabled: boolean; readonly apps: readonly CaptureAllowedApp[] } };
  readonly audio: {
    readonly enabled: boolean;
    readonly mic: boolean;
    readonly microphoneCommandsEnabled: boolean;
    readonly wakeEnabled: boolean;
    readonly speaker: boolean;
    readonly speakerDevices: readonly string[];
    readonly speakerIdentification: { readonly enabled: boolean; readonly modelPath: string | null };
    readonly debugDumpDir?: string | null;
  };
  readonly voiceOutput: { readonly enabled: boolean; readonly provider: "system" | "voicevox"; readonly rate: number; readonly voicevoxStyleId: number | null };
  readonly speech: {
    readonly locale: string;
    readonly mode: "pushToTalk" | "toggle";
    readonly confirmBeforeSend: boolean;
    readonly inputDevice: string;
  };
  readonly ui: {
    readonly avatarColor?: string | null;
    readonly avatarPath?: string | null;
    readonly theme: "system" | "light" | "dark";
    readonly font: string;
    readonly language: "ja" | "en";
    readonly thoughtBubble: boolean;
  };
  readonly keymap: {
    readonly captureRegion?: string | null;
    readonly microphone?: string | null;
    readonly togglePanel?: string | null;
    readonly toggleAvatar?: string | null;
    readonly toggleWatch?: string | null;
    readonly sendText?: string | null;
    readonly copyLastReply?: string | null;
    readonly sendKey: "enter" | "cmdEnter";
  };
  readonly popup: {
    readonly quickActions: {
      readonly text: readonly PopupQuickAction[];
      readonly image: readonly PopupQuickAction[];
    };
  };
  readonly bubble: {
    readonly keepLatest: boolean;
    readonly edgeRecall: boolean;
    readonly maxStack: number;
    readonly position: "bottom-right" | "top-right" | "bottom-left" | "top-left";
    readonly display: BubbleDisplaySelection;
  };
  readonly observer: ObserverConfig;
  readonly companion: CompanionConfig;
  readonly judge?: {
    readonly follow: boolean;
    readonly bundledConnectome?: "off" | "on";
    readonly composition?: "single" | "ensemble" | "weighted";
    readonly veto?: boolean;
    readonly modules?: readonly {
      readonly executable: string;
      readonly arguments: readonly string[];
      readonly environment: Readonly<Record<string, string>>;
      readonly weight: number;
    }[];
    readonly timeoutMs: number;
  };
  readonly chat: { readonly whileThinking: "queue" | "append" };
  readonly memory: MemoryConfig;
  readonly debug: { readonly enabled: boolean; readonly feedbackEnabled: boolean };
  readonly notification: {
    readonly mode: "bubble" | "os" | "both";
    readonly minPriority: "info" | "warning" | "critical";
    readonly bubbleDurationMs: number;
  };
  readonly retention: { readonly observationDays: number; readonly conversationDays: number };
}

export interface WatchAppConfig {
  readonly bundleId: string;
  readonly name: string;
  readonly enabled: boolean;
}

export interface RunningApplication {
  readonly bundleId: string;
  readonly name: string;
  readonly iconPng: readonly number[];
}

export interface AgentConfig {
  readonly provider: ProviderName;
  readonly model: string;
  readonly effort: string;
  readonly fastMode: boolean;
  readonly executable?: string | null;
  readonly stallTimeoutMs: number;
  readonly timeoutMs: number;
  readonly dailyCallLimit: number;
  readonly textTotalMaxChars: number;
  readonly changesMaxCount: number;
}

export interface ObserverProfile extends AgentConfig {
  readonly intervalMs: number;
}

export interface ObserverConfig {
  readonly vision: ObserverProfile;
  readonly hearing: ObserverProfile;
}

export const ASSERTIVENESS_GROUPS = {
  basic: ["low", "normal", "high"],
  modes: ["presentation", "meeting"],
} as const;
export const ASSERTIVENESS_LEVELS = [...ASSERTIVENESS_GROUPS.basic, ...ASSERTIVENESS_GROUPS.modes] as const;
export type Assertiveness = (typeof ASSERTIVENESS_LEVELS)[number];

export interface CompanionConfig {
  readonly emotionsEnabled: boolean;
  readonly provider: ProviderName;
  readonly model: string;
  readonly effort: string;
  readonly fastMode: boolean;
  readonly proactiveModel: string;
  readonly proactiveEffort: string;
  readonly proactiveFastMode: boolean | null;
  readonly proactiveIdleMs: number;
  readonly executable?: string | null;
  readonly persona: string;
  readonly displayName: string;
  readonly assertiveness: Assertiveness;
  readonly stallTimeoutMs: number;
  readonly timeoutMs: number;
  readonly dailyProactiveLimit: number | null;
  readonly wakeCoalesceMax: number;
  readonly sessionMaxCalls: number;
  readonly stuckAfterMs: number;
  readonly pendingDeliveryLimit: number;
  readonly pendingDeliveryMaxBytes: number;
  readonly contextRefreshCalls: number;
  readonly reviewTime: string;
  readonly reminders: readonly CompanionReminder[];
  readonly proactiveQuietMinutes: number;
}

export interface CompanionReminder { readonly id: string; readonly time: string; readonly theme: string }

export interface MemoryConfig {
  readonly enabled: boolean;
  readonly providerConsent: boolean;
  readonly graceMinutes: number;
  readonly dailyRetentionDays: number;
  readonly weeklyRetentionWeeks: number;
  readonly jobRetentionDays: number;
  readonly sourceMaxBytes: number;
  readonly promptMaxBytes: number;
  readonly factLimit: number;
  readonly factMaxBytes: number;
  readonly candidateLimit: number;
  readonly candidateMaxBytes: number;
  readonly storageMaxBytes: number;
  readonly factPromptDailyLimit: number;
}

export interface ConversationEntry {
  readonly schemaVersion: number;
  readonly id: string;
  readonly createdAt: string;
  readonly role: "user" | "companion";
  readonly message: string;
  readonly messageKind: "chat" | "progress" | "advice" | "encouragement" | "nudge" | "celebration" | "summary" | "tutorial" | "notice" | "setup" | "fact-confirmation" | "thought" | "system";
  readonly attachmentPath?: string;
  readonly attachmentText?: string;
  readonly tutorialResponseKey?: string;
  readonly causedByIds?: readonly string[];
  readonly notificationPriority: NotificationPriority;
}

export interface ConversationGeneration {
  readonly generation: number;
  readonly startedAt?: string;
  readonly firstMessage?: string;
  readonly entryCount: number;
}

export interface ObservationFrame {
  readonly trigger: "typing-paused" | "app-switched" | "timer";
  readonly frontApp: string | null;
  readonly app: string | null;
  readonly target: string;
  readonly ocrText?: string;
  readonly focus?: {
    readonly bundleId: string;
    readonly windowTitle?: string;
    readonly role: string;
    readonly title?: string;
    readonly description?: string;
    readonly value?: string;
  };
}

export interface ObservationEvent {
  readonly type: "error" | "test-failed" | "test-passed" | "build-failed" | "build-passed" | "commit" | "milestone" | "other";
  readonly detail: string;
}

export interface VisualObservation {
  readonly kind: "visual";
  readonly schemaVersion: number;
  readonly id: string;
  readonly createdAt: string;
  readonly windowStart: string;
  readonly windowEnd: string;
  readonly frameCount: number;
  readonly frames: readonly ObservationFrame[];
  readonly sourceFrameIds?: readonly string[];
  readonly sourceFramePaths?: Readonly<Record<string, string>>;
  readonly audioSegments?: readonly {
    readonly id: string;
    readonly time: string;
    readonly source: "microphone" | "speaker";
    readonly transcriptPath?: string;
    readonly speakerTag?: string;
    readonly speakerRegistryId?: string;
    readonly speakerStatus?: SpeakerIdentificationStatus;
  }[];
  readonly activity: string;
  readonly outline: string;
  readonly changes: readonly string[];
  readonly events: readonly ObservationEvent[];
  readonly guess?: string;
  readonly confidence?: "high" | "medium" | "low";
  readonly wakeCompanion: boolean;
}

export interface StagnationObservation {
  readonly eventId?: string;
  readonly eventCreatedAt?: string;
  readonly lastMeaningfulChangeAt: string;
  readonly elapsedMs: number;
  readonly activitySignals: boolean;
  readonly detail: string;
}

export interface NoChangeObservation {
  readonly kind: "no-change";
  readonly schemaVersion: number;
  readonly id: string;
  readonly createdAt: string;
  readonly windowStart: string;
  readonly windowEnd: string;
  readonly stagnation?: StagnationObservation;
}

export interface AudioObservation {
  readonly kind: "audio";
  readonly schemaVersion: number;
  readonly id: string;
  readonly createdAt: string;
  readonly windowStart: string;
  readonly windowEnd: string;
  readonly source: "microphone" | "speaker";
  readonly text: string;
  readonly segmentId?: string;
  readonly audioStartMs?: number;
  readonly audioEndMs?: number;
  readonly speakerId?: string;
  readonly speakerRegistryId?: string;
  readonly speakerStatus?: SpeakerIdentificationStatus;
  readonly speakerSegments?: readonly HearingSpeakerSegment[];
}

export interface HearingSpeakerSegment {
  readonly startMs: number;
  readonly endMs: number;
  readonly speakerId?: string;
  readonly speakerRegistryId?: string;
  readonly status: SpeakerIdentificationStatus;
  readonly text?: string;
}

export type ObservationRecord = VisualObservation | NoChangeObservation | AudioObservation;

export interface TranscriptRecord {
  readonly observationId?: string;
  readonly time: string;
  readonly source: string;
  readonly text: string;
  readonly speakerTag?: string;
  readonly speakerRegistryId?: string;
  readonly speakerStatus?: SpeakerIdentificationStatus;
  readonly audioStartMs?: number;
  readonly audioEndMs?: number;
  readonly transcriptPath?: string;
}

export type SpeakerIdentificationStatus = "identified" | "unknown" | "mixed" | "unavailable";

export interface DataFlowLog {
  readonly observations: readonly ObservationRecord[];
  readonly transcripts: readonly TranscriptRecord[];
}

export interface ConversationLogEntry {
  readonly observationId: string;
  readonly time: string;
  readonly source: string;
  readonly text: string;
  readonly speakerTag?: string;
  readonly speakerStatus?: SpeakerIdentificationStatus;
  readonly speakerName?: string;
  readonly audioStartMs?: number;
  readonly audioEndMs?: number;
  readonly speakerDecisionDetails?: readonly SpeakerDecisionDetails[];
}

export interface SpeakerDecisionDetails {
  readonly startMs: number;
  readonly endMs: number;
  readonly decisionVersion: string;
  readonly registryId?: string;
  readonly modelPackageDigest: string;
  readonly phase: string;
  readonly status: string;
  readonly reason: string;
  readonly candidates: readonly { readonly speakerId: string; readonly score: number;
    readonly role?: "adoption" | "top-below-threshold" | "top-margin-shortfall" | "lower-ranked" }[];
  readonly candidateNames: Readonly<Record<string, string>>;
  readonly candidateCount: number;
  readonly knownThreshold: number;
  readonly marginThreshold: number;
  readonly evidenceWindowCount: number;
  readonly voicedFrameCount: number;
  readonly supportingSamples: readonly {
    readonly segmentId: string; readonly startMs: number; readonly endMs: number;
    readonly anchorId: string; readonly anchorScore: number; readonly score: number;
  }[];
  readonly supportThreshold?: number;
  readonly newSpeakerSimilarityThreshold?: number;
  readonly minimumEnrollmentEvidenceWindowCount?: number;
  readonly minimumEnrollmentVoicedFrameCount?: number;
  readonly recentCandidateCount?: number;
  readonly recentMatchCount?: number;
  readonly recentBestScore?: number;
  readonly recentComparisons?: readonly {
    readonly segmentId: string; readonly startMs: number; readonly endMs: number; readonly score: number;
    readonly roles?: readonly ("adoption" | "enrollment-check" | "enrollment-veto" | "triad-check"
      | "triad-member" | "triad-support" | "unused")[];
  }[];
  readonly rolesRecorded?: boolean;
  readonly pendingConditions?: readonly ("evidence-windows" | "voiced-frames" | "no-triad"
    | "no-mutual-consensus" | "triad-voiced-frames" | "recent-similarity-veto" | "duplicate"
    | "already-corrected")[];
  readonly recentComparisonSources?: readonly {
    readonly segmentId: string; readonly startMs: number; readonly endMs: number;
    readonly time?: string; readonly text?: string;
  }[];
  readonly representativeIDCount?: number;
  readonly representativeMargin?: number;
  readonly decidedAt?: string;
  readonly decisionKind?: "initial" | "correction";
  readonly independentPriorCandidatePairCount?: number;
  readonly mutualConsensusPairCount?: number;
  readonly speechEligibleConsensusPairCount?: number;
  readonly consensusEvaluationSkipped?: boolean;
}

export interface ConversationLogEntryView {
  readonly observationId: string;
  readonly time: string;
  readonly source: string;
  readonly text: string;
  readonly speakerTag?: string;
  readonly speakerStatus?: SpeakerIdentificationStatus;
  readonly speakerName?: string;
  readonly audioStartMs?: number;
  readonly audioEndMs?: number;
  readonly speakerDecisionDetails?: readonly SpeakerDecisionDetails[];
  readonly speakerEditId: string | null;
  readonly speakerDetailsKey: { readonly observationId: string; readonly audioStartMs: number | null; readonly audioEndMs: number | null } | null;
}

export interface ConversationLogPage {
  readonly dates: readonly string[];
  readonly selectedDate: string;
  readonly entries: readonly ConversationLogEntry[];
  readonly truncated: boolean;
}

export interface ConversationLogSpeaker {
  readonly tag: string;
  readonly name: string | null;
}

export interface ConversationLogSpeakerEditor {
  readonly speakerId: string;
  readonly name: string;
  readonly saving: boolean;
  readonly error: string | null;
}

export interface SpeakerDirectoryState {
  readonly loading: boolean;
  readonly error: string | null;
  readonly speakers: readonly SpeakerSummary[] | null;
  readonly merged: readonly MergedSpeakers[] | null;
}

export interface ConversationLogState {
  readonly dates: readonly string[];
  readonly selectedDate: string | null;
  readonly filter: string | null;
  readonly speakers: readonly ConversationLogSpeaker[];
  readonly entries: readonly ConversationLogEntryView[];
  readonly speakerEditor: ConversationLogSpeakerEditor | null;
  readonly speakerDetails: ConversationLogEntry | null;
  readonly scrollToEnd?: { readonly request: number; readonly generation: number } | null;
  readonly truncated: boolean;
  readonly loading: boolean;
  readonly loadError: string | null;
  readonly deleteConfirmation: string | null;
  readonly deleting: boolean;
  readonly deleteError: string | null;
}

export interface CompanionDecision {
  readonly sequence: number;
  readonly occurredAt: string;
  readonly callId?: string;
  readonly emit: boolean;
  readonly messageKind: string;
  readonly message?: string;
  readonly thought?: string;
  readonly observationIds?: readonly string[];
}

export interface ProviderFailureSummary {
  readonly kind: "retryable" | "timeout" | "auth" | "unsupported" | "invalid-model" | "invalid-request" | "permission" | "quota" | "rate-limit" | "invalid-output";
  readonly model?: string;
}

export interface RuntimeLastError {
  readonly source?: "runtime" | "user-response" | "attachment-ocr" | "observer" | "companion" | "config";
  readonly userResponse?: { readonly inputId: string; readonly attempts: number; readonly provider?: ProviderFailureSummary };
  readonly userInputId?: string;
  readonly kind: string;
  readonly occurredAt: string;
  readonly message?: string;
  readonly issues?: readonly ConfigIssue[];
  readonly attachmentOcr?: {
    readonly inputId: string;
    readonly reason: "capability" | "helper-unavailable" | "recognition" | "no-text";
    readonly attempts: number;
    readonly retryable: boolean;
  };
}

export interface CompanionEmotions {
  readonly joy: number;
  readonly embarrassment: number;
  readonly concern: number;
  readonly surprise: number;
  readonly curiosity: number;
  readonly frustration: number;
}

export interface UtteranceFeedbackSummary {
  readonly revision: number;
  readonly sign: "positive" | "negative" | null;
  readonly comment: string | null;
  readonly feedStatus: "pending" | "applied" | "not-applied" | "unknown" | null;
}

export interface AppSnapshot {
  readonly connectomeDownload: {
    readonly phase: "idle" | "downloading" | "verifying" | "complete" | "failed";
    readonly receivedBytes: number;
    readonly totalBytes: number;
    readonly reason: string | null;
  };
  readonly connectomeStatus?: {
    readonly state: "off" | "manual" | "checking" | "ready" | "unavailable";
    readonly reason?: string | null;
    readonly packPath: string;
    readonly manifestSha256?: string | null;
  };
  readonly utteranceFeedback: Readonly<Record<string, UtteranceFeedbackSummary>>;
  readonly speakerDirectoryRevision?: number;
  readonly companionEmotions: CompanionEmotions;
  readonly revision: number;
  readonly configRevision: number;
  readonly config: CooSenpaiConfig;
  readonly observerRunning: boolean;
  readonly watchIntentActive: boolean;
  readonly observer: {
    readonly phase: "stopped" | "idle" | "capturing" | "thinking" | "suspended" | "error";
    readonly execution?: { readonly id: string; readonly startedAt: string; readonly role: "vision" | "hearing"; readonly effort: string; readonly attempt: number; readonly maxAttempts: number };
    readonly aiCallsToday: number;
    readonly lastCapturedAt?: string;
    readonly lastTrigger?: "typing-paused" | "app-switched" | "timer";
    readonly lastCaptureDisposition?: string;
    readonly frontApp?: string;
    readonly pendingFrameCount: number;
    readonly nextSendAt?: string;
    readonly lastObservation?: ObservationRecord;
    readonly lastVisualObservation?: VisualObservation;
    readonly ocrGateEnabled: boolean;
    readonly activitySignalsEnabled: boolean;
    readonly batteryMultiplier: number;
    readonly errorMessage?: string;
    readonly targets: readonly WatchTargetView[];
  };
  readonly companion: { readonly phase: "idle" | "thinking" | "error"; readonly ready: boolean; readonly totalCallsToday: number; readonly proactiveLimitReached: boolean };
  readonly notify: { readonly mode: string; readonly minimumPriority: string };
  readonly displays: { readonly items: readonly { readonly uuid: string; readonly name: string }[]; readonly loadFailed: boolean };
  readonly observerProviderLabel: string;
  readonly companionProviderLabel: string;
  readonly companionDisplayName: string;
  readonly temporaryAssertiveness?: {
    readonly value: Assertiveness;
    readonly expiresAt: string;
  };
  readonly conversation: readonly ConversationEntry[];
  readonly conversationGenerations: readonly ConversationGeneration[];
  readonly selectedConversationGeneration: number;
  readonly unreadCount: number;
  readonly screenRecordingStatus: "granted" | "not-granted" | "unknown";
  readonly screenRecordingMessage?: string;
  readonly screenRecordingRestartRequired: boolean;
  readonly signedBuild: boolean;
  readonly osVersion: { readonly major: number; readonly minor: number; readonly patch: number };
  readonly lastError?: RuntimeLastError;
  readonly companionRetryInSeconds?: number;
  readonly pendingDeliveries: number;
  readonly deliveryOutboxBlocked: boolean;
  readonly memoryStatus: MemoryStatus;
  readonly debugCatalog: DebugCatalog;
  readonly captureShortcutError?: string;
  readonly activeUserMessageId?: string;
  readonly workOffer?: WorkOffer | null;
  readonly userWorkPending: boolean;
  readonly cancelledUserMessageIds: readonly string[];
  readonly carriedCancelledUserMessageIds: readonly string[];
  readonly companionDraft?: string;
  readonly latestCompanionThought?: string;
  readonly latestCompanionDecision?: CompanionDecision;
  readonly latestJudgeDecision?: JudgeDecision;
  readonly latestUserInterruption?: { readonly sequence: number; readonly occurredAt: string; readonly observer: boolean; readonly proactive: boolean };
  readonly avatarImagePng?: readonly number[];
  readonly avatarImageLoadFailed: boolean;
  readonly providerUsage: {
    readonly callId?: string;
    readonly provider?: "codex" | "claude" | "opencode";
    readonly model?: string;
    readonly inputTokens?: number;
    readonly cachedInputTokens?: number;
    readonly outputTokens?: number;
    readonly totalTokens?: number;
  };
  readonly speech: SpeechView;
  readonly audio: AudioView;
  readonly onboarding: {
    readonly setupRequired: boolean;
    readonly tutorialActive: boolean;
    readonly finishPending: boolean;
    readonly resumePending: boolean;
    readonly chatInputEnabled: boolean;
    readonly currentStep?: "chat" | "text" | "image" | "voice" | "persona" | "watch";
    readonly skipHint?: string;
    readonly settingsHighlight?: "persona" | "watch";
    readonly highlightedSettings?: readonly string[];
  };
}

export interface PersonaDocument {
  readonly id: string;
  readonly body: string;
  readonly builtin: boolean;
  readonly versions: readonly { readonly id: string; readonly createdAt: string }[];
}

export interface SpeechView {
  readonly generation: number;
  readonly phase: "idle" | "starting" | "recording" | "finalizing" | "confirming" | "sending" | "cancelling";
  readonly partial: string;
  readonly microphonePermission: "not-determined" | "granted" | "denied" | "restricted" | "unavailable";
  readonly recognitionPermission: "not-determined" | "granted" | "denied" | "restricted" | "unavailable";
  readonly inputDevices: readonly { readonly id: string; readonly name: string }[];
  readonly warningKind?: string;
  readonly message?: string;
  readonly source?: "shortcut" | "composer" | "wake";
}

export type AudioLogEvent = {
  readonly id: string;
  readonly generation: number;
  readonly createdAt: string;
  readonly source: "microphone" | "speaker";
  readonly transcriptPath?: string;
} & (
  | { readonly stage: "recognizing" | "no-speech" }
  | { readonly stage: "confirmed"; readonly text: string }
);

export interface AudioView {
  readonly outputDevices: readonly { readonly id: string; readonly name: string }[];
  readonly outputDevicesLoadFailed: boolean;
  readonly outputDevicesMonitorFailed: boolean;
  readonly generation: number;
  readonly phase: "off" | "starting" | "listening" | "stopping" | "error";
  readonly speakerCapture: { readonly phase: "starting" | "running" | "paused" } | {
    readonly phase: "waiting" | "restarting" | "stopped";
    readonly reason: string;
    readonly reasonKind?: string;
  };
  readonly microphonePermission: "not-determined" | "granted" | "denied" | "restricted" | "unavailable";
  readonly recognitionPermission: "not-determined" | "granted" | "denied" | "restricted" | "unavailable";
  readonly screenCapturePermission: "granted" | "not-granted" | "unknown" | "not-required";
  readonly bluetoothCallMode: boolean;
  readonly warningKind?: string;
  readonly message?: string;
  readonly recentEvents: readonly AudioLogEvent[];
  readonly latestObservation?: {
    readonly id: string;
    readonly createdAt: string;
    readonly source: "microphone" | "speaker";
    readonly text: string;
  };
}

export interface SpeechPopupSnapshot {
  readonly revision: number;
  readonly companionDisplayName: string;
  readonly speech: SpeechView;
  readonly theme: "system" | "light" | "dark";
  readonly font: string;
  readonly language: "ja" | "en";
  readonly avatarColor?: string;
  readonly avatarImagePng?: readonly number[];
}

export interface WatchTargetView {
  readonly target: string;
  readonly name: string;
  readonly enabled: boolean;
  readonly foreground: boolean;
  readonly lastCapturedAt?: string;
  readonly lastTrigger?: string;
}


export interface CapturePopupSnapshot {
  readonly generation: number;
  readonly revision: number;
  readonly captureId: string;
  readonly attachmentKind: "image" | "text";
  readonly accessibilityPermissionRequired: boolean;
  readonly png?: readonly number[];
  readonly textPreview?: string;
  readonly textPreviewTruncated: boolean;
  readonly textTruncated: boolean;
  readonly textTruncatedCharacters: number;
  readonly quickActions: readonly PopupQuickAction[];
  readonly sendKey: "enter" | "cmdEnter";
  readonly companionDisplayName: string;
  readonly theme: "system" | "light" | "dark";
  readonly font: string;
  readonly avatarColor?: string;
  readonly avatarImagePng?: readonly number[];
  readonly language: "ja" | "en";
}

export interface PopupQuickAction {
  readonly label: string;
  readonly message: string;
}

export interface DebugGateRecord {
  readonly id: string;
  readonly createdAt: string;
  readonly trigger: string;
  readonly sent: boolean;
  readonly reason: string;
  readonly imageFile?: string;
  readonly ocrPreview?: string;
}

export interface DebugDetail {
  readonly sourceIds: readonly string[];
  readonly imageFiles: readonly string[];
  readonly ocrPreview?: string;
  readonly observerResponse?: unknown;
  readonly companionContext?: string;
}

export interface DebugWakeResult {
  readonly sourceId: string;
  readonly callId?: string;
  readonly status: "emitted" | "silent" | "deferred";
  readonly emit: boolean;
  readonly messageKind: string;
  readonly thought?: string;
  readonly message?: string;
}

export interface DebugCatalog {
  readonly details: readonly DebugDetail[];
  readonly latestGate?: DebugGateRecord;
}

export interface MemoryStatus {
  readonly enabled: boolean;
  readonly providerConsent: boolean;
  readonly dailyCount: number;
  readonly weeklyCount: number;
  readonly factCount: number;
  readonly candidateCount: number;
  readonly delayedJobs: number;
  readonly stale: boolean;
  readonly lastErrorKind?: "provider" | "invalidOutput" | "persistence" | "consent" | "sourceChanged" | "capacity";
  readonly retryAt?: string;
  readonly suggestConsolidation: boolean;
  readonly capacityBlocked: boolean;
}

export interface MemoryFact {
  readonly id: string;
  readonly text?: string;
  readonly confirmedAt: string;
  readonly sourceUserMessageIds: readonly string[];
}

export interface MemoryCandidate {
  readonly id: string;
  readonly text: string;
  readonly createdAt: string;
  readonly sourceUserMessageIds: readonly string[];
}

export interface MemoryFactUpdate {
  readonly id: string;
  readonly operation: "expire" | "merge" | "rewrite";
  readonly factIds: readonly string[];
  readonly replacement?: string;
  readonly reason: string;
  readonly createdAt: string;
}

export interface MemorySummary {
  readonly localDate?: string;
  readonly period?: string;
  readonly generatedAt: string;
  readonly text: string;
  readonly state: "current" | "stale";
}

export interface MemoryCatalog {
  readonly facts: readonly MemoryFact[];
  readonly candidates: readonly MemoryCandidate[];
  readonly updates: readonly MemoryFactUpdate[];
  readonly daily: readonly MemorySummary[];
  readonly weekly: readonly MemorySummary[];
}

export interface BubbleRecord {
  readonly id: string;
  readonly createdAt: string;
  readonly message: string;
  readonly messageKind: "advice" | "encouragement" | "nudge" | "celebration" | "summary" | "chat" | "progress" | "thought" | "tutorial" | "setup" | "notice" | "fact-confirmation";
  readonly notificationPriority: NotificationPriority;
  readonly causedBy?: string;
  readonly displayName: string;
  readonly persona: string;
  readonly avatarColor?: string;
  readonly conversationGeneration: number;
  readonly persistent: boolean;
  readonly interaction?: BubbleInteraction;
}

export interface BubbleInteraction {
  readonly select?: {
    readonly options: readonly { readonly value: string; readonly label: string }[];
    readonly selected: string;
    readonly action: string;
    readonly confirmLabel: string;
  };
  readonly secretInput?: {
    readonly value?: string;
    readonly label: string;
    readonly placeholder: string;
    readonly action: string;
    readonly submitLabel: string;
  };
  readonly actions: readonly { readonly id: string; readonly label: string }[];
  readonly detail?: string;
  readonly technicalDetail?: string;
}

export interface BubbleSnapshot {
  readonly generation: number;
  readonly records: readonly BubbleRecord[];
  readonly frontId: string | null;
  readonly historyIds: readonly string[];
  readonly reading: boolean;
  readonly theme: "system" | "light" | "dark";
  readonly font: string;
  readonly language: "ja" | "en";
  readonly position: "bottom-right" | "top-right" | "bottom-left" | "top-left";
  readonly avatarColor?: string;
  readonly avatarImagePng?: readonly number[];
  readonly workOffer?: WorkOffer | null;
  readonly workOfferOperationGeneration: number;
  readonly workOfferBusy: boolean;
  readonly workOfferError?: string | null;
}

export interface SettingsAppearancePreviewPayload {
  readonly theme: "system" | "light" | "dark";
  readonly font: string;
  readonly avatarColor: string;
  readonly bubblePosition: "bottom-right" | "top-right" | "bottom-left" | "top-left";
  readonly bubbleDisplay: BubbleDisplaySelection;
}

export interface ConfigIssue { readonly path: string; readonly message: string }
export type IpcResult<T> =
  | { readonly ok: true; readonly value: T; readonly issues?: readonly ConfigIssue[] }
  | { readonly ok: false; readonly error: { readonly message: string; readonly issues?: readonly ConfigIssue[] } };
export type ConfigPatch = Record<string, unknown>;
export interface CaptureAllowedApp { readonly bundleId: string; readonly name: string }

export interface SpeakerManagementPayload {
  readonly operation: "merge" | "undoMerge" | "reregister" | "delete" | "deleteAll";
  readonly sourceId?: string;
  readonly targetId?: string;
  readonly speakerId?: string;
}

export interface SpeakerSummary {
  readonly id: string;
  readonly name?: string;
}

export interface MergedSpeakers {
  readonly sourceId: string;
  readonly targetId: string;
  readonly sourceName?: string;
  readonly targetName?: string;
}

export interface SpeakerDirectory {
  readonly speakers: readonly SpeakerSummary[];
  readonly merged: readonly MergedSpeakers[];
}

export interface SpeakerRenamePayload {
  readonly speakerId: string;
  readonly name: string | null;
}
