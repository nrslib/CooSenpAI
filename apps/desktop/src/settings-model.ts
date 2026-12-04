import type { ProviderModelOptions, ProviderName } from "./types.js";
import { t, type Locale } from "./i18n/index.js";
import type { FormState } from "./settings-form.js";

export const CONFIG_REVISION_CONFLICT_MESSAGE = t("ja", "settings.revisionConflict");

export function isConfigRevisionConflict(message: string): boolean {
  return message === t("ja", "settings.revisionConflict") || message === t("en", "settings.revisionConflict");
}

export function settingsIssueHeading(hasSaveIssues: boolean, locale: Locale = "ja"): string {
  return t(locale, hasSaveIssues ? "settings.saveFailed" : "settings.check");
}

export function modelAfterProviderChange(
  provider: ProviderName,
  options: readonly ProviderModelOptions[],
): string | undefined {
  return options.find((option) => option.provider === provider)?.defaultModel;
}

export function effortCandidatesForModel(options: ProviderModelOptions, model: string): readonly string[] {
  const modelEfforts = options.modelEfforts[model];
  return [...new Set([...(modelEfforts ?? []), ...options.efforts])];
}

export function companionProviderChange(provider: ProviderName, model: string): Pick<FormState, "providerCompanion" | "companionModel" | "companionFastMode" | "proactiveModel" | "proactiveFastMode"> {
  return { providerCompanion: provider, companionModel: model, companionFastMode: false, proactiveModel: "", proactiveFastMode: null };
}

export function unavailableProviderMessage(detail?: string, locale: Locale = "ja"): string {
  return detail ?? t(locale, "settings.providerUnavailable");
}

export interface SettingsIssueTarget {
  readonly id: string;
}

const CONTROL_PATHS = new Set<string>([
  "companion.displayName", "companion.persona", "companion.assertiveness", "companion.emotionsEnabled",
  "companion.reviewTime", "chat.whileThinking",
  "observer.vision.provider", "observer.vision.model", "observer.vision.fastMode",
  "observer.vision.dailyCallLimit",
  "observer.hearing.provider", "observer.hearing.model", "observer.hearing.fastMode", "observer.hearing.dailyCallLimit",
  "judge.follow", "judge.timeoutMs",
  // Keep resolving issue paths emitted by legacy flat configuration files.
  "observer.provider", "observer.model", "observer.dailyCallLimit",
  "companion.provider", "companion.model", "companion.fastMode", "companion.proactiveModel", "companion.proactiveFastMode", "companion.dailyProactiveLimit",
  "memory.dailyRetentionDays",
  "memory.weeklyRetentionWeeks", "memory.factPromptDailyLimit",
  "memory.enabled", "memory.providerConsent", "watch.fullscreen", "watch.focusElement", "watch.ocrGate.executable",
  "capture.allowlist.enabled",
  "audio.microphoneCommandsEnabled", "audio.wakeEnabled", "audio.mic", "audio.speaker", "audio.speakerDevices", "audio.speakerIdentification.enabled",
  "voiceOutput.enabled", "voiceOutput.provider", "voiceOutput.rate", "voiceOutput.voicevoxStyleId",
  "work.approvalMode", "work.allowedRoots", "work.proactiveOffersEnabled",
  "notification.mode", "bubble.position", "bubble.display",
  "bubble.keepLatest", "bubble.edgeRecall",
  "notification.minPriority", "notification.bubbleDurationMs",
  "retention.observationDays",
  "retention.conversationDays", "speech.locale", "speech.mode",
  "speech.inputDevice", "keymap.captureRegion", "keymap.sendText",
  "keymap.copyLastReply", "keymap.microphone",
  "keymap.togglePanel", "keymap.toggleAvatar", "keymap.toggleWatch", "keymap.sendKey",
  "ui.avatarColor", "ui.theme", "ui.font",
  "ui.avatarPath",
  "ui.thoughtBubble", "speech.confirmBeforeSend", "debug.enabled", "debug.feedbackEnabled", "audio.debugDumpDir",
  "observer.vision.executable", "observer.hearing.executable", "companion.executable",
  "app.checkForUpdates", "app.launchAtLogin",
]);

export function settingsIssueTarget(path: string): SettingsIssueTarget {
  if (CONTROL_PATHS.has(path)) return { id: `setting-${path.replaceAll(".", "-")}` };
  if (matchesPath(path, [
    "companion.effort", "companion.proactiveEffort", "companion.proactiveIdleMs",
    "companion.stallTimeoutMs", "companion.timeoutMs",
  ])) return { id: "settings-ai" };
  if (/^popup\.quickActions\.(text|image)\[\d+\]\.(label|message)$/u.test(path)) {
    return { id: `setting-${path.replaceAll(".", "-")}` };
  }
  if (inPathFamily(path, "companion.reminders")) return { id: "settings-general-detail" };
  if (inPathFamily(path, "companion")) return { id: "settings-companion" };
  if (inPathFamily(path, "observer")) return { id: "settings-ai" };
  if (inPathFamily(path, "watch.apps")) return { id: "settings-watch-targets" };
  if (inPathFamily(path, "capture")) return { id: "settings-capture-allowlist" };
  if (path === "watch") return { id: "settings-watch-targets" };
  if (inPathFamily(path, "watch")) return { id: "settings-vision-detail" };
  if (inPathFamily(path, "audio")) return { id: "settings-audio" };
  if (inPathFamily(path, "chat")) return { id: "settings-general-detail" };
  if (inPathFamily(path, "memory")) return { id: "settings-memory" };
  if (inPathFamily(path, "voiceOutput")) return { id: "settings-voice-output" };
  if (inPathFamily(path, "speech")) return { id: "settings-speech" };
  if (inPathFamily(path, "keymap")) return { id: "settings-keyboard" };
  if (inPathFamily(path, "popup")) return { id: "settings-popup" };
  if (inPathFamily(path, "retention")) return { id: "settings-general-detail" };
  if (inPathFamily(path, "notification") || inPathFamily(path, "bubble")) {
    return { id: "settings-notification" };
  }
  if (inPathFamily(path, "ui")) return { id: "settings-appearance" };
  if (inPathFamily(path, "debug")) return { id: "settings-developer" };
  if (inPathFamily(path, "judge")) return { id: "settings-developer" };
  if (inPathFamily(path, "work")) return { id: "settings-work" };
  return { id: "settings-app" };
}

function inPathFamily(path: string, family: string): boolean {
  return path === family || path.startsWith(`${family}.`) || path.startsWith(`${family}[`);
}

function matchesPath(path: string, paths: readonly string[]): boolean {
  return paths.includes(path);
}
