import AVFoundation
import CoreMedia
import Foundation

protocol SpeechDeadline: AnyObject {
    func cancel()
}

protocol SpeechDeadlineScheduler {
    func schedule(after seconds: TimeInterval, action: @escaping () -> Void) -> SpeechDeadline
}

extension DispatchWorkItem: SpeechDeadline {}

struct MainQueueSpeechDeadlineScheduler: SpeechDeadlineScheduler {
    func schedule(after seconds: TimeInterval, action: @escaping () -> Void) -> SpeechDeadline {
        let item = DispatchWorkItem(block: action)
        DispatchQueue.main.asyncAfter(deadline: .now() + seconds, execute: item)
        return item
    }
}

enum SpeechOutput: Equatable {
    case partial(String)
    case final(String, words: [SpeechWordTiming])
    case error(kind: String, message: String)
    case closed
}

// tap からの音声は queue が所有し、状態遷移と analyzer 操作は指定した queue に限定する。
final class SpeechRecognitionSession: @unchecked Sendable {
    static let finalizationTimeout: TimeInterval = 30
    static let cancellationTimeout: TimeInterval = 30

    private enum Phase { case preparing, recording, finishing, closing, closed }
    private enum RecordingEnd {
        case finish, cancel, completed, cancelled, checkInput
        case failed(String, String)
        case automatic(String)
    }

    private let audio: SpeechAudioQueue
    private let analysis: SpeechAnalysis
    private let scheduler: SpeechDeadlineScheduler
    private let startRecording: () -> Void
    private let stopRecording: () -> Void
    private let recordingInputFailure: () -> String?
    private let onAutomaticStop: (String) -> Void
    private let emit: (SpeechOutput) -> Void
    private let diagnostic: (String) -> Void
    private let queue: DispatchQueue
    private let queueKey = DispatchSpecificKey<Void>()
    private var transcript: SpeechTranscript
    private var wordTimeline: [SpeechWordTiming] = []
    private var phase = Phase.preparing
    private var deadline: SpeechDeadline?
    private var inputEnded = false
    private var appendedFrames: AVAudioFramePosition = 0
    private var previousPartial: String?
    private var automaticStop: (kind: String, text: String)?

    init(
        locale: Locale,
        audio: SpeechAudioQueue,
        analysis: SpeechAnalysis,
        scheduler: SpeechDeadlineScheduler,
        queue: DispatchQueue,
        startRecording: @escaping () -> Void,
        stopRecording: @escaping () -> Void,
        recordingInputFailure: @escaping () -> String?,
        onAutomaticStop: @escaping (String) -> Void,
        emit: @escaping (SpeechOutput) -> Void,
        diagnostic: @escaping (String) -> Void
    ) {
        self.transcript = SpeechTranscript(locale: locale)
        self.audio = audio
        self.analysis = analysis
        self.scheduler = scheduler
        self.queue = queue
        self.startRecording = startRecording
        self.stopRecording = stopRecording
        self.recordingInputFailure = recordingInputFailure
        self.onAutomaticStop = onAutomaticStop
        self.emit = emit
        self.diagnostic = diagnostic
        queue.setSpecific(key: queueKey, value: ())
    }

    func start(finishRequested: Bool = false) {
        performSynchronously {
            if finishRequested { self.endRecordingOnQueue(.finish) }
            self.analysis.start { [weak self] event in self?.receive(event) }
        }
    }

    func audioAvailable() {
        performSynchronously { audioAvailableOnQueue() }
    }

    func append(_ buffer: AVAudioPCMBuffer) {
        performSynchronously {
            guard phase == .preparing || phase == .recording || phase == .finishing else { return }
            guard audio.enqueue(buffer) else { return }
            if phase == .recording || phase == .finishing { audioAvailableOnQueue() }
        }
    }

    private func audioAvailableOnQueue() {
        guard phase == .recording || phase == .finishing, !inputEnded else { return }
        if let failure = audio.failure {
            endRecordingOnQueue(.failed("audio", failure))
            return
        }
        do {
            for buffer in audio.takeAll() {
                try analysis.append(buffer)
                appendedFrames += AVAudioFramePosition(buffer.frameLength)
            }
            if phase == .finishing {
                inputEnded = true
                diagnostic("event=analysis-input-ended frames=\(appendedFrames)")
                analysis.finish()
            }
        } catch {
            endRecordingOnQueue(.failed("audio", "音声を認識用フォーマットへ変換・転送できませんでした"))
        }
    }

    private func receive(_ event: SpeechAnalysisEvent) {
        performSynchronously { receiveOnQueue(event) }
    }

    private func receiveOnQueue(_ event: SpeechAnalysisEvent) {
        guard phase != .closed else { return }
        switch event {
        case .ready:
            if phase == .preparing {
                phase = .recording
                startRecording()
            }
            audioAvailableOnQueue()
        case let .result(result):
            guard phase == .recording || phase == .finishing else { return }
            diagnostic("event=analysis-result isFinal=\(result.isFinal) finishRequested=\(phase == .finishing) chars=\(result.text.count) audioStart=\(result.audioRange.start.seconds) audioEnd=\(result.audioRange.end.seconds) resultsFinalizationTime=\(result.resultsFinalizationTime.seconds)")
            do {
                try transcript.record(result)
                mergeWordTimings(result)
                publishPartial(transcript.text)
            } catch {
                endRecordingOnQueue(.failed("recognition", "音声認識が不正な区間の結果を返しました"))
            }
        case let .finalizedThrough(time):
            guard phase == .recording || phase == .finishing else { return }
            do {
                try transcript.finalize(through: time)
                diagnostic("event=analysis-finalized-through audioTime=\(time.seconds)")
            } catch {
                endRecordingOnQueue(.failed("recognition", "音声認識が不正な確定時刻を返しました"))
            }
        case .completed:
            endRecordingOnQueue(.completed)
        case let .failed(failure):
            endRecordingOnQueue(.failed(failure.kind, failure.message))
        case .cancelled:
            endRecordingOnQueue(.cancelled)
        }
    }

    private func endRecordingOnQueue(_ ending: RecordingEnd) {
        guard phase != .closed else { return }
        // 終了の入口や通知順序によらず、録音を止める前の同じ入力状態で判断する。
        if phase == .recording {
            let failure = recordingInputFailure()
            if case .cancel = ending {
                cancelOnQueue()
                return
            }
            if let failure { beginAutomaticStop(reason: failure) }
        }
        guard phase != .closed else { return }
        switch ending {
        case .finish: finishOnQueue()
        case .cancel: cancelOnQueue()
        case .automatic(let reason):
            if phase == .recording { beginAutomaticStop(reason: reason) }
        case .checkInput: break
        case .completed:
            guard phase == .finishing else {
                if phase != .closing { failOnQueue("recognition", "音声認識が入力終了前に停止しました") }
                return
            }
            if automaticStop != nil {
                completeAutomaticStop()
                return
            }
            guard !transcript.hasUnfinalizedText else {
                failOnQueue("recognition", "音声認識が未確定の結果を残して終了しました")
                return
            }
            complete(transcript.finalizedText)
        case let .failed(kind, message):
            if phase != .closing { failOnQueue(kind, message) }
        case .cancelled:
            if phase != .closing { failOnQueue("recognition", "音声認識が予期せず取り消されました") }
            closeOnQueue()
        }
    }

    private func publishPartial(_ text: String) {
        guard text != previousPartial else { return }
        previousPartial = text
        emit(.partial(text))
    }

    private func mergeWordTimings(_ result: SpeechTranscription) {
        guard !result.words.isEmpty, CMTimeCompare(result.audioRange.duration, .zero) > 0 else { return }
        wordTimeline.removeAll {
            CMTimeCompare($0.start, result.audioRange.end) < 0
                && CMTimeCompare(result.audioRange.start, $0.end) < 0
        }
        wordTimeline.append(contentsOf: result.words)
        wordTimeline.sort { CMTimeCompare($0.start, $1.start) < 0 }
    }

    private func complete(_ text: String) {
        guard phase == .finishing else {
            if phase != .closing { failOnQueue("recognition", "音声認識が入力終了前に停止しました") }
            return
        }
        guard !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            failOnQueue("no-speech", "音声を認識できませんでした")
            return
        }
        diagnostic("event=session-final chars=\(text.count)")
        phase = .closing
        emit(.final(text, words: wordTimeline))
        closeOnQueue()
    }

    func stopAutomatically(reason: String) {
        performSynchronously { endRecordingOnQueue(.automatic(reason)) }
    }

    func checkRecordingInput() {
        performSynchronously { endRecordingOnQueue(.checkInput) }
    }

    private func beginAutomaticStop(reason: String) {
        automaticStop = (SpeechRecordingGuard.stopKind(reason: reason), transcript.text)
        onAutomaticStop(reason)
        finishOnQueue()
    }

    private func completeAutomaticStop() {
        guard phase == .finishing, let stop = automaticStop else { return }
        let kind = stop.kind
        let text = transcript.text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ? stop.text : transcript.text
        phase = .closing
        if text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            emit(.error(kind: kind == "recording-limit" ? "no-speech" : "input-device-stopped",
                        message: kind == "recording-limit" ? "音声を認識できませんでした" : "マイクが切り替わったか応答しなくなったため、録音を止めました"))
        } else {
            emit(.final(text, words: wordTimeline))
        }
        analysis.cancel()
        closeOnQueue()
    }

    func finish() {
        performSynchronously { endRecordingOnQueue(.finish) }
    }

    private func finishOnQueue() {
        guard phase == .preparing || phase == .recording else { return }
        let wasPreparing = phase == .preparing
        phase = .finishing
        audio.stopAccepting()
        stopRecording()
        deadline = scheduler.schedule(after: Self.finalizationTimeout) { [weak self] in
            guard let self else { return }
            self.performSynchronously {
                guard self.phase == .finishing || self.phase == .closing else { return }
                if self.phase == .finishing, self.automaticStop != nil {
                    self.completeAutomaticStop()
                    return
                }
                if self.phase == .finishing {
                    self.phase = .closing
                    self.diagnostic("event=analysis-final-timeout")
                    self.emit(.error(kind: "recognition", message: "音声認識の確定処理が30秒以内に完了しませんでした"))
                    self.analysis.cancel()
                }
                self.closeOnQueue()
            }
        }
        if !wasPreparing { audioAvailableOnQueue() }
    }

    func cancel() {
        performSynchronously { endRecordingOnQueue(.cancel) }
    }

    private func cancelOnQueue() {
        guard phase == .preparing || phase == .recording || phase == .finishing else { return }
        beginCloseOnQueue()
    }

    func fail(_ kind: String, _ message: String) {
        performSynchronously { endRecordingOnQueue(.failed(kind, message)) }
    }

    private func failOnQueue(_ kind: String, _ message: String) {
        guard phase == .preparing || phase == .recording || phase == .finishing else { return }
        if phase == .finishing, automaticStop != nil {
            completeAutomaticStop()
            return
        }
        beginCloseOnQueue(error: .error(kind: kind, message: message))
    }

    private func beginCloseOnQueue(error: SpeechOutput? = nil) {
        let mustStop = phase != .finishing
        phase = .closing
        audio.discard()
        if mustStop {
            stopRecording()
            deadline = scheduler.schedule(after: Self.cancellationTimeout) { [weak self] in
                self?.performSynchronously { self?.closeOnQueue() }
            }
        }
        if let error { emit(error) }
        analysis.cancel()
    }

    private func closeOnQueue() {
        guard phase != .closed else { return }
        phase = .closed
        deadline?.cancel()
        deadline = nil
        audio.discard()
        emit(.closed)
    }

    private func performSynchronously(_ action: () -> Void) {
        if DispatchQueue.getSpecific(key: queueKey) != nil {
            action()
        } else {
            queue.sync(execute: action)
        }
    }
}

// タイマーと停止判断は録音を所有する helper だけが持つ。tap は到着時刻だけを更新する。
final class SpeechRecordingGuard: @unchecked Sendable {
    static let bufferTimeout: TimeInterval = 3
    static let toggleLimit: TimeInterval = 300
    private let scheduler: SpeechDeadlineScheduler
    private let now: () -> TimeInterval
    private let inputFailure: () -> String?
    private let stopRecording: (String) -> Void
    private let lock = NSLock()
    private var lastBuffer: TimeInterval = 0
    private var configurationChanged = false
    private var checkDeadline: SpeechDeadline?
    private var limitDeadline: SpeechDeadline?
    private var active = false

    init(scheduler: SpeechDeadlineScheduler, now: @escaping () -> TimeInterval,
         inputFailure: @escaping () -> String?, stopRecording: @escaping (String) -> Void) {
        self.scheduler = scheduler
        self.now = now
        self.inputFailure = inputFailure
        self.stopRecording = stopRecording
    }

    static func baselineInputDevice(followsDefault: Bool, selectedDevice: UInt32?, defaultDevice: UInt32?) -> UInt32? {
        followsDefault ? defaultDevice : selectedDevice
    }

    static func inputFailure(followsDefault: Bool, selectedDevice: UInt32?, defaultDevice: UInt32?,
                             isAlive: Bool, engineRunning: Bool) -> String? {
        if followsDefault, defaultDevice != selectedDevice { return "default-input-changed" }
        if selectedDevice == nil || !isAlive { return "input-device-lost" }
        if !engineRunning { return "engine-stopped" }
        return nil
    }

    static func stopKind(reason: String) -> String {
        switch reason {
        case "recording-limit": return "recording-limit"
        case "engine-stopped", "buffer-timeout": return "recording-stopped"
        default: return "input-device-stopped"
        }
    }

    func start(toggle: Bool) {
        active = true
        bufferArrived()
        scheduleCheck()
        if toggle {
            limitDeadline = scheduler.schedule(after: Self.toggleLimit) { [weak self] in
                self?.stop(reason: "recording-limit")
            }
        }
    }

    func bufferArrived() {
        lock.lock()
        lastBuffer = now()
        lock.unlock()
    }

    private func scheduleCheck() {
        checkDeadline = scheduler.schedule(after: 0.25) { [weak self] in
            guard let self, self.active else { return }
            if let reason = self.failureReason() {
                self.stop(reason: reason)
            } else {
                self.scheduleCheck()
            }
        }
    }

    func noteConfigurationChange() {
        lock.lock()
        configurationChanged = true
        lock.unlock()
    }

    func failureReason() -> String? {
        guard active else { return nil }
        lock.lock()
        let changed = configurationChanged
        let elapsed = now() - lastBuffer
        lock.unlock()
        if changed { return "configuration-change" }
        if let reason = inputFailure() { return reason }
        if elapsed >= Self.bufferTimeout { return "buffer-timeout" }
        return nil
    }

    func stop(reason: String) {
        guard active else { return }
        let reason = failureReason() ?? reason
        cancel()
        stopRecording(reason)
    }

    func cancel() {
        active = false
        checkDeadline?.cancel()
        limitDeadline?.cancel()
        checkDeadline = nil
        limitDeadline = nil
    }
}
