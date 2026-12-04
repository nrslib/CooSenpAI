import AVFoundation
import AudioToolbox
import CoreAudio
import CoreMedia
import CoreGraphics
import Darwin
import Foundation
@preconcurrency import ScreenCaptureKit
import Speech

final class HearingDiagnosticOutput {
    static let maximumPending = 128

    private let queue = DispatchQueue(label: "dev.nrslib.coosenpai.hearing.stderr", qos: .utility)
    private let lock = NSLock()
    private let write: (Data) -> Bool
    private var pending = 0
    private var dropped: UInt64 = 0
    private var totalDropped: UInt64 = 0
    private var finished = false

    init(write: @escaping (Data) -> Bool) { self.write = write }

    func emit(_ message: String) {
        lock.lock()
        guard !finished, pending < Self.maximumPending else {
            dropped += 1
            totalDropped += 1
            lock.unlock()
            return
        }
        pending += 1
        queue.async { [self] in
            let written = write(Data("\(message)\n".utf8))
            lock.lock()
            pending -= 1
            if !written { totalDropped += 1 }
            let omitted = dropped
            dropped = 0
            lock.unlock()
            if omitted > 0 {
                if !write(Data("diagnostic-output dropped=\(omitted)\n".utf8)) {
                    lock.lock()
                    totalDropped += 1
                    lock.unlock()
                }
            }
        }
        lock.unlock()
    }

    func finish(_ completion: @escaping (UInt64) -> Void) {
        lock.lock()
        finished = true
        queue.async { [self] in
            lock.lock()
            let count = totalDropped
            lock.unlock()
            completion(count)
        }
        lock.unlock()
    }
}

private let stderrIsNonblocking: Bool = {
    let flags = fcntl(STDERR_FILENO, F_GETFL)
    return flags >= 0 && fcntl(STDERR_FILENO, F_SETFL, flags | O_NONBLOCK) == 0
}()

private func writeDiagnostic(_ data: Data) -> Bool {
    guard stderrIsNonblocking else { return false }
    return data.withUnsafeBytes { bytes in
        guard let base = bytes.baseAddress else { return true }
        var written = 0
        while written < bytes.count {
            let count = Darwin.write(STDERR_FILENO, base.advanced(by: written), bytes.count - written)
            if count > 0 { written += count; continue }
            if count < 0 && errno == EINTR { continue }
            return false
        }
        return true
    }
}

private let hearingDiagnosticOutput = HearingDiagnosticOutput(write: writeDiagnostic)
private let debugInputPlaybackRate = 1.0
private let hearingEventLineLimit = 256 * 1024
private let maximumCorrectionsPerFinal = 32

enum ContinuingAudioInputFailureKind: String, CaseIterable {
    case conversion = "audio-conversion"
    case bufferCopy = "audio-buffer-copy"
    case format = "audio-format"

    func event(message: String) -> [String: Any] {
        ["event": "warning", "kind": rawValue, "message": message]
    }
}

private func monotonicNanoseconds() -> UInt64 {
    DispatchTime.now().uptimeNanoseconds
}

func speakerIdentificationAudioStart(
    source: AudioSource,
    preRoll: [PendingAudioBuffer],
    currentAudioStartNanoseconds: UInt64
) -> UInt64? {
    guard source == .microphone, !preRoll.isEmpty else {
        return currentAudioStartNanoseconds
    }
    var preRollDuration: UInt64 = 0
    for audio in preRoll {
        guard let duration = audioDurationNanoseconds(for: audio.buffer) else { return nil }
        preRollDuration += duration
    }
    return currentAudioStartNanoseconds >= preRollDuration
        ? currentAudioStartNanoseconds - preRollDuration : 0
}

private struct EnqueuedAudioBufferAppendTarget: AudioBufferAppendTarget {
    let enqueue: (AVAudioPCMBuffer, Double) -> Void

    func append(_ buffer: AVAudioPCMBuffer, rms: Double) {
        enqueue(buffer, rms)
    }
}

final class HearingEventOutput {
    static let maximumPending = 64

    struct Snapshot {
        let pending: Int
        let peak: Int
        let rejected: UInt64
    }

    private let queue = DispatchQueue(label: "dev.nrslib.coosenpai.hearing.events", qos: .utility)
    private let lock = NSLock()
    private let write: (Data) -> Void
    private var pending = 0
    private var peak = 0
    private var rejected: UInt64 = 0
    private var overloaded = false
    private var onOverload: ((@escaping () -> Void) -> Void)?
    private var overloadSources: [AudioSource] = []
    private var finished = false

    init(write: @escaping (Data) -> Void) {
        self.write = write
    }

    func setOverloadHandler(
        for sources: Set<AudioSource>, _ handler: @escaping (@escaping () -> Void) -> Void
    ) {
        precondition(!sources.isEmpty)
        lock.lock()
        overloadSources = AudioSource.allCases.filter { sources.contains($0) }
        onOverload = handler
        lock.unlock()
    }

    private static func overloadEvent(for source: AudioSource, rejected: UInt64) -> [String: Any] {
        return [
            "event": "error", "kind": source.outputOverloadKind,
            "message": "source=\(source.rawValue) 標準出力の取り込みが追いつかず停止しました rejected=\(rejected)",
        ]
    }

    @discardableResult
    func emit(_ value: [String: Any], afterWrite: (() -> Void)? = nil) -> Bool {
        guard let data = try? JSONSerialization.data(withJSONObject: value) else { return false }
        lock.lock()
        guard !finished else { lock.unlock(); return false }
        if overloaded || pending >= Self.maximumPending {
            rejected += 1
            let first = !overloaded
            overloaded = true
            if first {
                let sources = overloadSources
                pending += max(1, sources.count)
                peak = max(peak, pending)
                queue.async { [self] in
                    lock.lock()
                    let count = rejected
                    rejected = 0
                    lock.unlock()
                    if sources.isEmpty {
                        let failure: [String: Any] = [
                            "event": "error", "kind": "helper-output-overflow",
                            "message": "標準出力の取り込みが追いつかず停止しました rejected=\(count)",
                        ]
                        write(try! JSONSerialization.data(withJSONObject: failure) + Data("\n".utf8))
                    } else {
                        for source in sources {
                            let failure = Self.overloadEvent(for: source, rejected: count)
                            write(try! JSONSerialization.data(withJSONObject: failure) + Data("\n".utf8))
                        }
                    }
                    lock.lock()
                    pending -= max(1, sources.count)
                    lock.unlock()
                }
            }
            let handler = first ? onOverload : nil
            lock.unlock()
            handler? { [self] in
                // 停止通知が先に届いても、過負荷エラーの書き込み後に受け付けを再開する。
                queue.async { [self] in
                    lock.lock()
                    overloaded = false
                    lock.unlock()
                }
            }
            return false
        }
        pending += 1
        peak = max(peak, pending)
        queue.async { [self] in
            write(data + Data("\n".utf8))
            lock.lock()
            pending -= 1
            lock.unlock()
            afterWrite?()
        }
        lock.unlock()
        return true
    }

    func whenDrained(_ completion: @escaping () -> Void) {
        lock.lock()
        queue.async(execute: completion)
        lock.unlock()
    }

    func snapshot() -> Snapshot {
        lock.lock()
        defer { lock.unlock() }
        return Snapshot(pending: pending, peak: peak, rejected: rejected)
    }

    func finish(with event: [String: Any], completion: @escaping () -> Void) {
        guard let data = try? JSONSerialization.data(withJSONObject: event) else {
            preconditionFailure("closed event must be serializable")
        }
        lock.lock()
        precondition(!finished)
        finished = true
        pending += 1
        peak = max(peak, pending)
        queue.async { [self] in
            write(data + Data("\n".utf8))
            lock.lock()
            pending -= 1
            lock.unlock()
            completion()
        }
        lock.unlock()
    }

    func drainSynchronously() {
        lock.lock()
        finished = true
        lock.unlock()
        queue.sync {}
    }
}

extension AudioSource {
    var outputOverloadKind: String {
        self == .speaker ? "system-audio-overflow" : "microphone-audio-overflow"
    }
}

func configureHearingOutputOverload(
    _ output: HearingEventOutput, sources: Set<AudioSource>,
    disable: @escaping (AudioSource, @escaping () -> Void) -> Void
) {
    output.setOverloadHandler(for: sources) { completion in
        let lock = NSLock()
        var remaining = sources.count
        for source in AudioSource.allCases where sources.contains(source) {
            disable(source) {
                lock.lock()
                remaining -= 1
                let allStopped = remaining == 0
                lock.unlock()
                if allStopped { completion() }
            }
        }
    }
}

let hearingEventOutput = HearingEventOutput { FileHandle.standardOutput.write($0) }

@discardableResult
private func emit(_ value: [String: Any]) -> Bool {
    hearingEventOutput.emit(value)
}

private func exitAfterEmittedErrors() -> Never {
    hearingEventOutput.drainSynchronously()
    exit(2)
}

func boundedSpeakerCorrectionEvent(_ event: [String: Any]) -> ([String: Any], Int) {
    guard let corrections = event["speakerCorrections"] as? [[String: Any]] else {
        return (event, 0)
    }
    var bounded = event
    bounded.removeValue(forKey: "speakerCorrections")
    var selected: [[String: Any]] = []
    for correction in corrections.prefix(maximumCorrectionsPerFinal) {
        selected.append(correction)
        bounded["speakerCorrections"] = selected
        if let data = try? JSONSerialization.data(withJSONObject: bounded),
           data.count <= hearingEventLineLimit {
            continue
        }
        // Rust は判定詳細の必須項目と根拠を検証するため、削らず次の final に残す。
        selected.removeLast()
        break
    }
    if selected.isEmpty {
        bounded.removeValue(forKey: "speakerCorrections")
    } else {
        bounded["speakerCorrections"] = selected
    }
    return (bounded, selected.count)
}

private func emitStderr(_ message: String) {
    hearingDiagnosticOutput.emit(message)
}

private let speakerLoadLogQueue = DispatchQueue(
    label: "dev.nrslib.coosenpai.hearing.speaker-load-log", qos: .utility
)

func emitSpeakerLoadDiagnostic(_ message: String, via diagnostic: @escaping (String) -> Void) {
    speakerLoadLogQueue.async { diagnostic(message) }
}

final class SpeakerProcessingLoad {
    enum Admission: Equatable {
        case accepted
        case rejected
        case stopRequired
    }

    struct Snapshot {
        let pending: Int
        let peak: Int
        let rejected: UInt64
    }

    private let lock = NSLock()
    private var maximumPending: Int?
    private var pending = 0
    private var peak = 0
    private var rejected: UInt64 = 0
    private var stopRequested = false
    private var reportedAt = Date.distantPast

    func configure(maximumPending: Int) {
        precondition(maximumPending > 0)
        lock.lock()
        self.maximumPending = maximumPending
        lock.unlock()
    }

    func reserve() -> Admission {
        lock.lock()
        defer { lock.unlock() }
        guard let maximumPending else { preconditionFailure("speaker processing capacity is missing") }
        if stopRequested {
            rejected += 1
            return .rejected
        }
        guard pending < maximumPending else {
            rejected += 1
            stopRequested = true
            return .stopRequired
        }
        pending += 1
        peak = max(peak, pending)
        return .accepted
    }

    func finish() {
        lock.lock()
        pending -= 1
        lock.unlock()
    }

    func snapshotIfDue(force: Bool) -> Snapshot? {
        lock.lock()
        defer { lock.unlock() }
        let now = Date()
        guard force || now.timeIntervalSince(reportedAt) >= 5 else { return nil }
        reportedAt = now
        return Snapshot(pending: pending, peak: peak, rejected: rejected)
    }
}

final class SpeakerBufferPool {
    private let lock = NSLock()
    private var available: [AVAudioPCMBuffer]

    init?(format: AVAudioFormat, capacity: SpeakerBufferCapacity) {
        var buffers: [AVAudioPCMBuffer] = []
        buffers.reserveCapacity(Int(capacity.slotCount))
        for _ in 0..<capacity.slotCount {
            guard let buffer = AVAudioPCMBuffer(pcmFormat: format, frameCapacity: capacity.frameCapacity) else {
                return nil
            }
            buffers.append(buffer)
        }
        available = buffers
    }

    func take() -> AVAudioPCMBuffer? {
        lock.lock()
        defer { lock.unlock() }
        return available.popLast()
    }

    func put(_ buffer: AVAudioPCMBuffer) {
        lock.lock()
        available.append(buffer)
        lock.unlock()
    }
}

private func permissionName(_ status: AVAuthorizationStatus) -> String {
    switch status {
    case .notDetermined: return "not-determined"
    case .authorized: return "granted"
    case .denied: return "denied"
    case .restricted: return "restricted"
    @unknown default: return "unavailable"
    }
}

private func permissionName(_ status: SFSpeechRecognizerAuthorizationStatus) -> String {
    switch status {
    case .notDetermined: return "not-determined"
    case .authorized: return "granted"
    case .denied: return "denied"
    case .restricted: return "restricted"
    @unknown default: return "unavailable"
    }
}

private func speechAuthorizationStatusName(
    _ status: SFSpeechRecognizerAuthorizationStatus
) -> String {
    switch status {
    case .notDetermined: return "notDetermined"
    case .authorized: return "authorized"
    case .denied: return "denied"
    case .restricted: return "restricted"
    @unknown default: return "unknown"
    }
}

private enum RecognitionCancellationTimeoutStage {
    case cancellationTimeout
    case graceExpired
}

final class HearingSession: NSObject, SCStreamOutput, SCStreamDelegate, @unchecked Sendable {
    private let startupStartedAt = monotonicNanoseconds()
    private var reportedFirstAudioSamples: Set<AudioSource> = []
    private let locale: Locale
    private let engine: SpeechEngine
    private let inputDevice: String
    private let exclusionLock = NSLock()
    private var excludedProcessPIDs: [pid_t]
    private let parentPID: pid_t?
    private let sources: Set<AudioSource>
    private let debugInputWavPath: String?
    private let debugDumpAppendedPath: String?
    private let debugRequestAuth: Bool
    private let debugRequestScreenCaptureAuth: Bool
    private let speakerIdentificationEnabled: Bool
    private let speechAnalysisFactory: ((AVAudioFormat) -> SpeechAnalysis)?
    private let speakerMusicGateForTesting: Bool
    private var speakerIdentifier: SpeakerIdentificationCoordinator?
    private(set) var speakerSegmentStarts: [Int: UInt64] = [:]
    private(set) var speakerSegmentEnds: [Int: UInt64] = [:]
    private(set) var speakerRecognitionAudioEnds: [Int: UInt64] = [:]
    private(set) var speakerIdentificationAudioOffsets: [Int: UInt64] = [:]
    // VAD の candidateSince と、話者特徴へ渡す最初の PCM の開始時刻は一致しない。
    private(set) var speakerFeatureSpeechTimelines: [Int: SpeakerFeatureSpeechTimeline] = [:]
    private let sourceLock = NSLock()
    private let audioProcessingQueue = DispatchQueue(
        label: "dev.nrslib.coosenpai.hearing.processing",
        qos: .userInitiated
    )
    private let audioProcessingQueueKey = DispatchSpecificKey<Void>()
    private let speakerProcessingLoad = SpeakerProcessingLoad()
    private var speakerBufferPool: SpeakerBufferPool?
    private var nextTranscriptPublication: [AudioSource: Int] = [:]
    private var nextTranscriptToEmit: [AudioSource: Int] = [:]
    private var readyTranscriptPublications: [AudioSource: [Int: () -> Void]] = [:]
    private var transcriptDrainCallbacks: [() -> Void] = []
    private var recognitionStates: RecognitionSegmentController<SpeechRecognitionSession>
    private var restartTrackers: [AudioSource: RecognitionRestartTracker] = [:]
    private var cancellationTimeoutRecoveryTrackers: [
        AudioSource: RecognitionCancellationTimeoutRecoveryTracker
    ] = [:]
    private var recognitionTimeoutWorkItems: [AudioSource: DispatchWorkItem] = [:]
    private var recognitionCancellationWorkItems: [AudioSource: DispatchWorkItem] = [:]
    private var pendingDrainWorkItems: [AudioSource: DispatchWorkItem] = [:]
    private var voiceActivity: [AudioSource: VoiceActivityDetector] = [
        .microphone: VoiceActivityDetector(configuration: .standard),
        .speaker: VoiceActivityDetector(configuration: .standard),
    ]
    private var wakeIdleMonitor = WakeIdleMonitor(configuration: .standard)
    private let wakeIdleRevokedOutput: ([String: Any]) -> Void
    private var speakerMusicGate: SpeakerMusicGateSegment?
    private var speakerMusicGatePreRollCount = 0
    private(set) var speakerMusicGateToken = 0
    private var speakerMusicGateDisabled = false
    private var sourceAvailability: AudioSourceAvailability
    private var audioEngine: AVAudioEngine?
    // Protected by sourceLock; keep the invalidated token until replacement starts.
    private var microphoneInputGeneration: MicrophoneInputGeneration?
    private var microphoneConfigurationObserver: NSObjectProtocol?
    private var defaultInputListener: AudioObjectPropertyListenerBlock?
    private lazy var microphoneRecovery = MicrophoneInputRecovery { [weak self] in
        self?.restartMicrophoneInput()
    }
    private var debugInputPlayer: DebugInputWavPlayer?
    private var appendedAudioDump: AppendedAudioDump?
    private var debugDumpOnly = false
    private var debugDumpOnlyGeneration: Int?
    private let speakerDeviceFactory: (() throws -> SpeakerAudioCapture)?
    private let speakerBackend: SpeakerBackend
    private let speakerDevices: [String]
    private var speakerAudioTap: SpeakerAudioTap?
    private var speakerScreenCapture: SpeakerScreenCapture?

    func updateExcludedProcessPIDs(_ pids: [pid_t]) {
        dispatchPrecondition(condition: .onQueue(.main))
        guard let parentPID, sources.contains(.speaker) else { return }
        let candidates = Array(Set(pids)).sorted()
        let verifiedCount = candidates.filter { isCurrentSiblingHelper($0, parentPID: parentPID) }.count
        exclusionLock.lock()
        excludedProcessPIDs = candidates
        exclusionLock.unlock()
        emitStderr("audio-tap-exclusion update received=\(pids.count) verified=\(verifiedCount)")
        speakerAudioTap?.updateExcludedProcessPIDs(candidates)
    }

    private func currentExcludedProcessPIDs() -> [pid_t] {
        exclusionLock.lock()
        defer { exclusionLock.unlock() }
        return excludedProcessPIDs
    }

    func armWakeIdle(generation: Int) {
        audioProcessingQueue.async { [weak self] in
            guard let self, !self.isTerminal(), self.isSourceActive(.microphone),
                  self.recognitionStates.currentGeneration(for: .microphone) == nil else { return }
            _ = self.wakeIdleMonitor.arm(generation: generation)
        }
    }

    private var microphoneStarted = false
    private var speakerStarted = false
    private var speakerInputGeneration: UInt64 = 1
    private var speakerInputGenerationsByRecognitionGeneration: [Int: UInt64] = [:]
    private var microphoneAuthorization: AVAuthorizationStatus?
    private var recognitionAuthorization: SFSpeechRecognizerAuthorizationStatus?
    private var terminal = false
    private var readySent = false
    private var tapInstalled = false
    private var microphoneStats = AudioStats()
    private var speakerStats = AudioStats()
    private var statsTimer: DispatchSourceTimer?
    private var noBufferWarningTimer: DispatchSourceTimer?
    private var reportedReceivedFormats: Set<AudioSource> = []
    private var reportedRequestFormats: Set<AudioSource> = []
    private var reportedAppendFormats: Set<AudioSource> = []
    private var reportedAudioConversionErrors: Set<AudioSource> = []
    private var reportedAudioMonoConversionErrors: Set<AudioSource> = []
    private var reportedAudioBufferCopyErrors: Set<AudioSource> = []
    private var reportedAudioVolumeErrors: Set<AudioSource> = []
    private var reportedAudioScaleWarnings: Set<AudioSource> = []
    private var reportedPendingOverflows: Set<AudioSource> = []
    private var audioInputFailureTrackers: [AudioSource: AudioInputFailureTracker] = [
        .microphone: AudioInputFailureTracker(),
        .speaker: AudioInputFailureTracker(),
    ]
    private var pendingSourceDisables: Set<AudioSource> = []
    private var debugInputEnded = false

    init(
        locale: Locale,
        engine: SpeechEngine,
        inputDevice: String,
        excludedProcessPIDs: [pid_t] = [],
        parentPID: pid_t? = nil,
        sources: Set<AudioSource>,
        debugInputWavPath: String?,
        debugDumpAppendedPath: String?,
        debugRequestAuth: Bool,
        speakerBackend: SpeakerBackend,
        speakerDevices: [String] = [],
        speakerIdentificationEnabled: Bool = false,
        speakerModelPath: String? = nil,
        speakerLedgerPath: String? = nil,
        speakerSessionID: String? = nil,
        speakerDeviceFactory: (() throws -> SpeakerAudioCapture)? = nil,
        debugRequestScreenCaptureAuth: Bool = false,
        speechAnalysisFactory: ((AVAudioFormat) -> SpeechAnalysis)? = nil,
        speakerMusicGateForTesting: Bool = false,
        wakeIdleRevokedOutput: @escaping ([String: Any]) -> Void = { value in _ = emit(value) }
    ) {
        self.wakeIdleRevokedOutput = wakeIdleRevokedOutput
        self.speakerDeviceFactory = speakerDeviceFactory
        self.speakerBackend = speakerBackend
        self.speakerDevices = speakerDevices
        self.locale = locale
        self.engine = engine
        self.inputDevice = inputDevice
        self.excludedProcessPIDs = excludedProcessPIDs
        self.parentPID = parentPID
        self.sources = sources
        self.debugInputWavPath = debugInputWavPath
        self.debugDumpAppendedPath = debugDumpAppendedPath
        self.debugRequestAuth = debugRequestAuth
        self.debugRequestScreenCaptureAuth = debugRequestScreenCaptureAuth
        self.speechAnalysisFactory = speechAnalysisFactory
        self.speakerMusicGateForTesting = speakerMusicGateForTesting
        self.speakerIdentificationEnabled = speakerIdentificationEnabled
            && sources.count == 1
        self.recognitionStates = RecognitionSegmentController(
            pendingCapacityNanoseconds: pendingAudioWindowCapacityNanoseconds,
            preRollCapacityNanoseconds: preRollAudioWindowCapacityNanoseconds
        )
        self.sourceAvailability = AudioSourceAvailability(sources: sources)
        if self.speakerIdentificationEnabled, let source = sources.first {
            do {
                guard let speakerLedgerPath else {
                    throw SpeakerIdentificationFailure.ledgerPathMissing
                }
                self.speakerIdentifier = try SpeakerIdentificationCoordinator(
                    modelPath: speakerModelPath,
                    ledgerPath: speakerLedgerPath,
                    source: source,
                    sessionID: speakerSessionID,
                    log: emitStderr,
                    status: { status in
                        emit([
                            "event": "speaker-identification",
                            "status": status.rawValue,
                        ])
                    }
                )
            } catch {
                emitStderr(
                    "speaker-identification unavailable reason=\(error.localizedDescription)"
                )
                emit([
                    "event": "speaker-identification",
                    "status": SpeakerIdentificationPreparationStatus.unavailable.rawValue,
                ])
            }
        }
        audioProcessingQueue.setSpecific(key: audioProcessingQueueKey, value: ())
    }

    func syncOnAudioProcessingQueue<T>(_ body: () -> T) -> T {
        if DispatchQueue.getSpecific(key: audioProcessingQueueKey) != nil {
            return body()
        }
        return audioProcessingQueue.sync(execute: body)
    }

    func reserveTranscriptPublication(for source: AudioSource) -> Int {
        let ordinal = nextTranscriptPublication[source, default: 0]
        nextTranscriptPublication[source] = ordinal + 1
        return ordinal
    }

    func publishTranscriptInOrder(
        source: AudioSource,
        ordinal: Int,
        action: @escaping () -> Void
    ) {
        readyTranscriptPublications[source, default: [:]][ordinal] = action
        while let ready = readyTranscriptPublications[source]?.removeValue(
            forKey: nextTranscriptToEmit[source, default: 0]
        ) {
            nextTranscriptToEmit[source, default: 0] += 1
            ready()
        }
        if !hasUnpublishedTranscripts() {
            let callbacks = transcriptDrainCallbacks
            transcriptDrainCallbacks.removeAll()
            for callback in callbacks { callback() }
        }
        if isDebugInputEnded() {
            closeDebugInputIfFinished()
        }
    }

    func hasUnpublishedTranscript(for source: AudioSource) -> Bool {
        nextTranscriptToEmit[source, default: 0]
            != nextTranscriptPublication[source, default: 0]
    }

    private func hasUnpublishedTranscripts() -> Bool {
        AudioSource.allCases.contains { hasUnpublishedTranscript(for: $0) }
    }

    func whenTranscriptsPublished(_ completion: @escaping () -> Void) {
        let register = { [self] in
            if hasUnpublishedTranscripts() {
                transcriptDrainCallbacks.append(completion)
            } else {
                completion()
            }
        }
        if DispatchQueue.getSpecific(key: audioProcessingQueueKey) != nil {
            register()
        } else {
            audioProcessingQueue.async(execute: register)
        }
    }

    private func emitTranscriptEvent(_ event: [String: Any], source: AudioSource) {
        syncOnAudioProcessingQueue {
            let ordinal = reserveTranscriptPublication(for: source)
            publishTranscriptInOrder(source: source, ordinal: ordinal) {
                emit(event)
            }
        }
    }

    func currentRecognitionGeneration(for source: AudioSource) -> Int? {
        sourceLock.lock()
        let generation = recognitionStates.currentGeneration(for: source)
        sourceLock.unlock()
        return generation
    }

    private func emitStartupStage(for source: AudioSource, stage: String, phase: String) {
        let elapsedMilliseconds = (monotonicNanoseconds() - startupStartedAt) / 1_000_000
        emitStderr(
            "audio-startup source=\(source.rawValue) stage=\(stage) phase=\(phase) elapsed-ms=\(elapsedMilliseconds) main-thread=\(Thread.isMainThread)"
        )
    }

    private func recordFirstAudioSample(for source: AudioSource) {
        sourceLock.lock()
        let isFirst = reportedFirstAudioSamples.insert(source).inserted
        sourceLock.unlock()
        if isFirst {
            emitStartupStage(for: source, stage: "first-sample", phase: "received")
        }
    }

    func authorizeAndStart() {
        if debugRequestScreenCaptureAuth {
            requestScreenCaptureAuthorizationForDebug()
            return
        }
        if debugRequestAuth {
            requestSpeechAuthorizationForDebug()
            return
        }
        guard engine == .sf else {
            for source in sources {
                emitStartupStage(for: source, stage: "speech-authorization", phase: "skipped")
            }
            emitStderr("speech-auth status=not-required engine=\(engine.name)")
            guard prepareAppendedAudioDump() else { return }
            startDiagnostics()
            recognitionAuthorization = .authorized
            let microphone = AVCaptureDevice.authorizationStatus(for: .audio)
            if debugInputWavPath != nil {
                handleMicrophoneAuthorization(.authorized, speechStatus: .authorized)
            } else if sources.contains(.microphone) {
                requestMicrophone { [weak self] microphone in
                    DispatchQueue.main.async {
                        self?.handleMicrophoneAuthorization(microphone, speechStatus: .authorized)
                    }
                }
            } else {
                handleMicrophoneAuthorization(microphone, speechStatus: .authorized)
            }
            return
        }
        for source in sources {
            emitStartupStage(for: source, stage: "speech-authorization", phase: "begin")
        }
        let speechStatus = SFSpeechRecognizer.authorizationStatus()
        for source in sources {
            emitStartupStage(for: source, stage: "speech-authorization", phase: "end")
        }
        emitStderr("speech-auth status=\(speechAuthorizationStatusName(speechStatus))")
        guard speechStatus == .authorized else {
            if let debugInputWavPath,
               debugDumpAppendedPath != nil,
               sources == Set([AudioSource.microphone]) {
                guard prepareAppendedAudioDump() else { return }
                startDiagnostics()
                microphoneAuthorization = .authorized
                recognitionAuthorization = speechStatus
                startDebugDumpOnlyInput(
                    debugInputWavPath,
                    .authorized,
                    speechStatus
                )
                return
            }
            fail(
                "permission-speech",
                "音声認識の使用が許可されていません: status=\(speechAuthorizationStatusName(speechStatus))"
            )
            return
        }
        guard prepareAppendedAudioDump() else { return }
        startDiagnostics()
        if debugInputWavPath != nil {
            handleMicrophoneAuthorization(.authorized, speechStatus: speechStatus)
        } else if sources.contains(.microphone) {
            requestMicrophone { [weak self] microphone in
                DispatchQueue.main.async {
                    self?.handleMicrophoneAuthorization(microphone, speechStatus: speechStatus)
                }
            }
        } else {
            handleMicrophoneAuthorization(
                AVCaptureDevice.authorizationStatus(for: .audio),
                speechStatus: speechStatus
            )
        }
    }

    private func prepareAppendedAudioDump() -> Bool {
        guard let debugDumpAppendedPath else { return true }
        do {
            appendedAudioDump = try AppendedAudioDump(
                directoryURL: URL(fileURLWithPath: debugDumpAppendedPath, isDirectory: true)
            )
            emitStderr("audio-dump directory=\(debugDumpAppendedPath)")
            return true
        } catch {
            fail(
                "debug-dump",
                "追加音声ダンプを初期化できませんでした: \(errorDetails(error))"
            )
            return false
        }
    }

    private func requestSpeechAuthorizationForDebug() {
        guard engine == .sf else {
            emitStderr("speech-auth status=not-required engine=\(engine.name)")
            close()
            return
        }
        SFSpeechRecognizer.requestAuthorization { [weak self] status in
            DispatchQueue.main.async {
                guard let self, !self.isTerminal() else { return }
                emitStderr(
                    "speech-auth status=\(speechAuthorizationStatusName(status))"
                )
                self.close()
            }
        }
    }

    private func requestScreenCaptureAuthorizationForDebug() {
        guard #available(macOS 10.15, *) else {
            emitStderr("screen-capture-auth status=unavailable reason=macOS-10.15-required")
            close()
            return
        }
        if CGPreflightScreenCaptureAccess() {
            emitStderr("screen-capture-auth status=granted")
            close()
            return
        }
        let requested = CGRequestScreenCaptureAccess()
        let requestResult = requested ? "granted" : "pending"
        emitStderr("screen-capture-auth request=issued result=\(requestResult)")
        if requested {
            emitStderr("screen-capture-auth status=granted")
            close()
            return
        }
        pollScreenCaptureAuthorization(attempt: 0)
    }

    @available(macOS 10.15, *)
    private func pollScreenCaptureAuthorization(attempt: Int) {
        guard !isTerminal() else { return }
        if CGPreflightScreenCaptureAccess() {
            emitStderr("screen-capture-auth status=granted")
            close()
            return
        }
        guard attempt < 120 else {
            emitStderr(
                "screen-capture-auth status=denied "
                    + "reason=システム設定の「プライバシーとセキュリティ」→「画面収録とシステムオーディオ録音」で HearingE2E を許可してから再実行してください"
            )
            close()
            return
        }
        DispatchQueue.main.asyncAfter(deadline: .now() + .milliseconds(500)) { [weak self] in
            self?.pollScreenCaptureAuthorization(attempt: attempt + 1)
        }
    }

    private func handleMicrophoneAuthorization(
        _ microphone: AVAuthorizationStatus,
        speechStatus: SFSpeechRecognizerAuthorizationStatus
    ) {
        guard !isTerminal() else { return }
        microphoneAuthorization = microphone
        if sources.contains(.microphone), debugInputWavPath == nil, microphone != .authorized {
            disableSource(
                .microphone,
                kind: "permission-microphone",
                message: "マイクの使用が許可されていません"
            )
            guard !isTerminal() else { return }
        }
        handleRecognitionAuthorization(microphone, speechStatus)
    }

    private func handleRecognitionAuthorization(
        _ microphone: AVAuthorizationStatus,
        _ recognition: SFSpeechRecognizerAuthorizationStatus
    ) {
        guard !isTerminal() else { return }
        recognitionAuthorization = recognition
        guard recognition == .authorized else {
            fail("permission-speech", "音声認識の使用が許可されていません")
            return
        }
        if sources.contains(.microphone) {
            if isSourceActive(.microphone) {
                startMicrophone(microphone, recognition)
            }
        }
        if sources.contains(.speaker) {
            if isSourceActive(.speaker) {
                startSpeaker(microphone, recognition)
            }
        }
        if sources.isEmpty {
            fail("arguments", "入力源が指定されていません")
        }
    }

    private func requestMicrophone(_ completion: @escaping @Sendable (AVAuthorizationStatus) -> Void) {
        emitStartupStage(for: .microphone, stage: "authorization", phase: "begin")
        let status = AVCaptureDevice.authorizationStatus(for: .audio)
        emitStartupStage(for: .microphone, stage: "authorization", phase: "end")
        guard status == .notDetermined else {
            completion(status)
            return
        }
        AVCaptureDevice.requestAccess(for: .audio) { granted in
            completion(granted ? .authorized : .denied)
        }
    }

    private func startMicrophone(
        _ microphone: AVAuthorizationStatus,
        _ recognition: SFSpeechRecognizerAuthorizationStatus
    ) {
        dispatchPrecondition(condition: .onQueue(.main))
        guard !isTerminal(), isSourceActive(.microphone) else { return }
        if let debugInputWavPath {
            startDebugInput(debugInputWavPath, microphone, recognition)
            return
        }
        emitStartupStage(for: .microphone, stage: "input-device", phase: "begin")
        let token = beginMicrophoneInputGeneration()
        var followsDefaultInput = inputDevice == "default"
        emitStartupStage(for: .microphone, stage: "engine-create", phase: "begin")
        let engine = AVAudioEngine()
        let input = engine.inputNode
        emitStartupStage(for: .microphone, stage: "engine-create", phase: "end")
        let selectedInputDeviceID: AudioDeviceID
        if followsDefaultInput {
            do {
                selectedInputDeviceID = try useDefaultInputDevice(inputNode: input)
            } catch {
                disableSource(
                    .microphone,
                    kind: "input-device",
                    message: "システム既定のマイクを利用できません: \(errorDetails(error))"
                )
                return
            }
        } else {
            do {
                selectedInputDeviceID = try selectInputDevice(inputDevice, inputNode: input)
            } catch {
                do {
                    selectedInputDeviceID = try useDefaultInputDevice(inputNode: input)
                    followsDefaultInput = true
                } catch {
                    disableSource(
                        .microphone,
                        kind: "input-device",
                        message: "選択したマイクとシステム既定のマイクを利用できません: \(errorDetails(error))"
                    )
                    return
                }
                emit([
                    "event": "warning",
                    "kind": "input-device-fallback",
                    "message": "選択したマイクを利用できないため、システム既定を使います",
                ])
            }
        }
        emitStartupStage(for: .microphone, stage: "input-device", phase: "end")
        audioEngine = engine
        do {
            emitStartupStage(for: .microphone, stage: "voice-processing", phase: "begin")
            try input.setVoiceProcessingEnabled(true)
            let voiceProcessingEnabled = input.isVoiceProcessingEnabled
            guard voiceProcessingEnabled else {
                throw HearingError.voiceProcessingDisabled
            }
            if #available(macOS 14.0, *) {
                input.voiceProcessingOtherAudioDuckingConfiguration = .init(
                    enableAdvancedDucking: false,
                    duckingLevel: .min
                )
                emitStderr(
                    "voice-processing microphone enabled=\(voiceProcessingEnabled) ducking-level=min advanced-ducking=false"
                )
            } else {
                emitStderr(
                    "voice-processing microphone enabled=\(voiceProcessingEnabled) ducking=not-configured reason=macos<14"
                )
            }
            emitStartupStage(for: .microphone, stage: "voice-processing", phase: "end")
        } catch {
            disableSource(
                .microphone,
                kind: "voice-processing",
                message: "macOS 標準の音声処理を有効化できませんでした: \(errorDetails(error))"
            )
            return
        }
        do {
            emitStartupStage(for: .microphone, stage: "tap-install", phase: "begin")
            // Voice Processing の有効化で入出力フォーマットが変わるため、ここで再取得する。
            let format = input.outputFormat(forBus: 0)
            try installAudioTap(on: input, bufferSize: 1_024, format: format) {
                [weak self] buffer, time in
                self?.receiveMicrophone(buffer, at: time, generation: token)
            }
            tapInstalled = true
            emitStartupStage(for: .microphone, stage: "tap-install", phase: "end")
            emitStderr(
                "audio-format microphone tap=\(audioFormatDescription(format)) append=pending"
            )
        } catch {
            disableSource(
                .microphone,
                kind: "audio-microphone",
                message: "マイクの音声タップを設置できませんでした: \(errorDetails(error))"
            )
            return
        }
        do {
            emitStartupStage(for: .microphone, stage: "engine-prepare", phase: "begin")
            engine.prepare()
            emitStartupStage(for: .microphone, stage: "engine-prepare", phase: "end")
            emitStartupStage(for: .microphone, stage: "engine-start", phase: "begin")
            try engine.start()
            emitStartupStage(for: .microphone, stage: "engine-start", phase: "end")
            let inputDiagnostic = microphoneDeviceDiagnostic(deviceID: selectedInputDeviceID)
            emitStderr("microphone-input name=\(inputDiagnostic.name) bluetooth=\(inputDiagnostic.bluetooth.map(String.init) ?? "unknown")")
            if let bluetooth = inputDiagnostic.bluetooth {
                emit(["event": "microphone-device", "bluetooth": bluetooth])
            }
            microphoneStarted = true
            observeMicrophoneInput(engine, generation: token,
                                   followsDefaultInput: followsDefaultInput,
                                   initialDefaultDevice: followsDefaultInput ? selectedInputDeviceID : nil)
            emitReadyIfPossible(microphone, recognition)
        } catch {
            disableSource(
                .microphone,
                kind: "audio-microphone",
                message: "マイクの音声入力を開始できませんでした: \(errorDetails(error))"
            )
        }
    }

    func beginMicrophoneInputGeneration() -> MicrophoneInputGeneration {
        dispatchPrecondition(condition: .onQueue(.main))
        let generation = microphoneRecovery.begin()
        sourceLock.lock()
        microphoneInputGeneration = generation
        sourceLock.unlock()
        return generation
    }

    private func observeMicrophoneInput(
        _ engine: AVAudioEngine, generation: MicrophoneInputGeneration,
        followsDefaultInput: Bool, initialDefaultDevice: AudioDeviceID?
    ) {
        microphoneConfigurationObserver = NotificationCenter.default.addObserver(
            forName: .AVAudioEngineConfigurationChange, object: engine, queue: nil
        ) { [weak self, weak engine] _ in
            // AVAudioEngine posts on its internal queue. Tear down only after returning.
            DispatchQueue.main.async {
                guard let self, let engine, self.audioEngine === engine,
                      !engine.isRunning else { return }
                self.microphoneRecovery.requestRestart(for: generation)
            }
        }
        if !engine.isRunning {
            microphoneRecovery.requestRestart(for: generation)
        }
        guard followsDefaultInput else { return }
        let listener: AudioObjectPropertyListenerBlock = { [weak self] _, _ in
            guard defaultInputDeviceID() != initialDefaultDevice else { return }
            self?.microphoneRecovery.requestRestart(for: generation)
        }
        var address = defaultInputDeviceAddress()
        let status = AudioObjectAddPropertyListenerBlock(
            AudioObjectID(kAudioObjectSystemObject), &address, .main, listener
        )
        if status == noErr {
            defaultInputListener = listener
        } else {
            emitStderr("microphone default-input observer failed status=\(status)")
        }
        if defaultInputDeviceID() != initialDefaultDevice {
            microphoneRecovery.requestRestart(for: generation)
        }
    }

    func stopMicrophoneInput() {
        dispatchPrecondition(condition: .onQueue(.main))
        microphoneRecovery.stop()
        if let observer = microphoneConfigurationObserver {
            NotificationCenter.default.removeObserver(observer)
            microphoneConfigurationObserver = nil
        }
        if let listener = defaultInputListener {
            var address = defaultInputDeviceAddress()
            AudioObjectRemovePropertyListenerBlock(
                AudioObjectID(kAudioObjectSystemObject), &address, .main, listener
            )
            defaultInputListener = nil
        }
        if let engine = audioEngine {
            if engine.isRunning { engine.stop() }
            if tapInstalled { engine.inputNode.removeTap(onBus: 0) }
        }
        audioEngine = nil
        microphoneStarted = false
        tapInstalled = false
    }

    private func restartMicrophoneInput() {
        dispatchPrecondition(condition: .onQueue(.main))
        guard !isTerminal(), isSourceActive(.microphone),
              let microphoneAuthorization, let recognitionAuthorization else { return }
        stopMicrophoneInput()
        resetRecognitionInput(for: .microphone)
        emitStderr("microphone input changed; rebuilding audio engine")
        startMicrophone(microphoneAuthorization, recognitionAuthorization)
    }

    func resetRecognitionInput(
        for source: AudioSource,
        advanceSpeakerInputGeneration: Bool = false
    ) {
        sourceLock.lock()
        let timeout = recognitionTimeoutWorkItems.removeValue(forKey: source)
        let cancellation = recognitionCancellationWorkItems.removeValue(forKey: source)
        audioInputFailureTrackers.removeValue(forKey: source)
        pendingSourceDisables.remove(source)
        sourceLock.unlock()
        timeout?.cancel()
        cancellation?.cancel()
        let state = syncOnAudioProcessingQueue {
            let state = recognitionStates.resetInput(for: source)
            if source == .speaker {
                if let generation = state?.generation {
                    speakerInputGenerationsByRecognitionGeneration.removeValue(forKey: generation)
                }
                if advanceSpeakerInputGeneration {
                    speakerInputGeneration += 1
                }
            }
            pendingDrainWorkItems.removeValue(forKey: source)?.cancel()
            if source == .microphone, let generation = wakeIdleMonitor.revoke() {
                wakeIdleRevokedOutput([
                    "event": "wake-idle-revoked",
                    "source": source.rawValue,
                    "generation": generation,
                ])
            }
            voiceActivity[source]?.resetToWaiting()
            if source == .speaker {
                speakerMusicGate = nil
                speakerMusicGatePreRollCount = 0
            }
            if speakerIdentificationEnabled, let generation = state?.generation {
                discardSpeakerIdentification(generation: generation)
            }
            return state
        }
        if let state, !state.sessionTerminalArrived, !state.sessionCancellationRequested {
            cancelRecognitionSession(state.session, for: source,
                                     generation: state.generation, reason: .inputChanged)
        }
    }

    private func receiveMicrophone(
        _ buffer: AVAudioPCMBuffer, at time: AVAudioTime, generation: MicrophoneInputGeneration
    ) {
        guard generation.isValid, !isTerminal(), isSourceActive(.microphone) else { return }
        guard time.isHostTimeValid else {
            disableSource(.microphone, kind: "microphone-clock", message: "マイク音声の取得時刻を取得できませんでした")
            return
        }
        let timestamp = AudioConvertHostTimeToNanos(time.hostTime)
        recordFirstAudioSample(for: .microphone)
        processReceivedAudioBuffer(
            buffer, for: .microphone, frameCount: UInt64(buffer.frameLength),
            generation: generation, appendTo: EnqueuedAudioBufferAppendTarget { [weak self] buffer, rms in
                guard let self else { return }
                self.audioProcessingQueue.async { [weak self] in
                    guard generation.isValid else { return }
                    self?.processAudioBuffer(buffer, for: .microphone, rms: rms, at: timestamp)
                }
            }
        )
    }

    private func startDebugInput(
        _ path: String,
        _ microphone: AVAuthorizationStatus,
        _ recognition: SFSpeechRecognizerAuthorizationStatus
    ) {
        do {
            let player = try DebugInputWavPlayer(
                path: path,
                playbackRate: debugInputPlaybackRate
            )
            debugInputPlayer = player
            emitStderr(
                "audio-debug-input source=\(player.source.rawValue) format=\(audioFormatDescription(player.format)) frames=\(player.frameLength) playbackRate=\(debugInputPlaybackRate)"
            )
            player.start(
                onBuffer: { [weak self] buffer in
                    self?.receive(buffer, for: .microphone)
                },
                onCompletion: { [weak self] result in
                    self?.debugInputDidFinish(result)
                }
            )
            microphoneStarted = true
            emitReadyIfPossible(microphone, recognition)
        } catch {
            disableSource(
                .microphone,
                kind: "debug-input",
                message: "デバッグ用 WAV を開始できませんでした: \(errorDetails(error))"
            )
        }
    }

    private func startDebugDumpOnlyInput(
        _ path: String,
        _ microphone: AVAuthorizationStatus,
        _ recognition: SFSpeechRecognizerAuthorizationStatus
    ) {
        guard appendedAudioDump != nil else {
            fail("debug-dump", "追加音声ダンプが初期化されていません")
            return
        }
        do {
            let player = try DebugInputWavPlayer(
                path: path,
                playbackRate: debugInputPlaybackRate
            )
            sourceLock.lock()
            guard !terminal, sourceAvailability.isActive(.microphone) else {
                sourceLock.unlock()
                return
            }
            debugDumpOnly = true
            debugDumpOnlyGeneration = 1
            sourceLock.unlock()
            debugInputPlayer = player
            emitStderr(
                "audio-debug-input mode=dump-only speech-auth=\(speechAuthorizationStatusName(recognition)) source=\(player.source.rawValue) format=\(audioFormatDescription(player.format)) frames=\(player.frameLength) playbackRate=\(debugInputPlaybackRate)"
            )
            player.start(
                onBuffer: { [weak self] buffer in
                    self?.receive(buffer, for: .microphone)
                },
                onCompletion: { [weak self] result in
                    self?.debugInputDidFinish(result)
                }
            )
            microphoneStarted = true
            emitReadyIfPossible(microphone, recognition)
        } catch {
            disableSource(
                .microphone,
                kind: "debug-input",
                message: "デバッグ用 WAV のダンプを開始できませんでした: \(errorDetails(error))"
            )
        }
    }

    private func startSpeaker(
        _ microphone: AVAuthorizationStatus,
        _ recognition: SFSpeechRecognizerAuthorizationStatus
    ) {
        guard !isTerminal(), isSourceActive(.speaker) else { return }
        emitStderr("speaker-capture backend=\(speakerBackend.rawValue) event=start")
        if speakerBackend == .processTap {
            if #available(macOS 14.2, *) {
                startSpeakerAudioTap(microphone, recognition)
            } else {
                disableSource(.speaker, kind: "arguments", message: "process-tap には macOS 14.2 以降が必要です")
            }
            return
        }
        emitStartupStage(for: .speaker, stage: "task", phase: "scheduled")
        let device = ScreenCaptureSpeakerDevice(output: self, stage: { [weak self] stage, phase in
            self?.emitStartupStage(for: .speaker, stage: stage, phase: phase)
        }, diagnostic: emitStderr)
        let capture = SpeakerScreenCapture(device: device, diagnostic: emitStderr)
        speakerScreenCapture = capture
        capture.start(onReady: { [weak self] in
            guard let self, !self.isTerminal(), self.isSourceActive(.speaker) else { return }
            self.emitStartupStage(for: .speaker, stage: "ready-dispatch", phase: "received")
            emit(["event": "warning", "kind": "system-audio-restored", "message": "スピーカー音声の取得を開始しました"])
            self.speakerStarted = true
            self.emitReadyIfPossible(microphone, recognition)
        }, onFailure: { [weak self] error in
            guard let self else { return }
            self.disableSource(.speaker, kind: "screen-capture",
                message: "スピーカーの音声入力を開始できませんでした: \(self.errorDetails(error))")
        })
    }

    @available(macOS 14.2, *)
    private func startSpeakerAudioTap(
        _ microphone: AVAuthorizationStatus,
        _ recognition: SFSpeechRecognizerAuthorizationStatus
    ) {
        // ScreenCaptureKit shares replayd's queue with screenshots from other apps.
        // Core Audio taps keep audio startup independent of that queue.
        let selectedUIDs = speakerDevices
        let capture = SpeakerAudioTap(diagnostic: emitStderr, makeDevice: { [weak self] in
            guard let self else { throw SpeakerAudioTapError.allocation }
            if let factory = self.speakerDeviceFactory { return try factory() }
            return try CoreAudioSpeakerDevice(selectedUIDs: selectedUIDs, excludedProcessPIDs: self.currentExcludedProcessPIDs(), parentPID: self.parentPID, diagnostic: emitStderr, onStage: { stage, phase in
                self.emitStartupStage(for: .speaker, stage: stage, phase: phase)
            })
        })
        speakerAudioTap = capture
        capture.start(
            onPrepared: { [weak self] format, capacity in
                guard let self else { throw SpeakerAudioTapError.allocation }
                try self.prepareSpeakerBuffers(format: format, capacity: capacity)
            },
            onBeforeReopen: { [weak self] completion in
                guard let self else { completion(); return }
                self.audioProcessingQueue.async { [self] in
                    self.speakerBufferPool = nil
                    completion()
                }
            },
            onReady: { [weak self] format, reconfigured in
                guard let self, !self.isTerminal(), self.isSourceActive(.speaker) else { return }
                if reconfigured {
                    self.readySent = false
                    self.resetRecognitionInput(for: .speaker)
                    emitStderr("speaker output changed; rebuilt audio tap")
                }
                emit(["event": "warning", "kind": "system-audio-restored", "message": "スピーカー音声の取得を再開しました"])
                emitStderr(
                    "audio-format speaker capture=sampleRate=\(Int(format.sampleRate)) channels=\(format.channelCount) commonFormat=unknown-until-first-sample converted-append=mono-float32"
                )
                emitStderr("audio-tap format=\(audioFormatDescription(format))")
                emit(["event": "speaker-format", "sampleRate": Int(format.sampleRate)])
                self.speakerStarted = true
                self.emitReadyIfPossible(microphone, recognition)
            },
            onBuffer: { [weak self] captured in
                guard let self, !self.isTerminal(), self.isSourceActive(.speaker) else { return }
                self.recordFirstAudioSample(for: .speaker)
                self.receiveSpeakerCapturedBuffer(captured)
            },
            onInterruption: { [weak self] error in
                guard let self, !self.isTerminal(), self.isSourceActive(.speaker) else { return }
                self.resetRecognitionInput(
                    for: .speaker,
                    advanceSpeakerInputGeneration: error.kind == "system-audio-reconfiguring"
                )
                if error.kind == "system-audio-reconfiguring" {
                    self.speakerStarted = false
                }
                if (error.kind == "speaker-device-missing" || error.kind == "system-audio-device-list"), !self.speakerStarted {
                    emit(["event": "warning", "kind": "speaker-device-waiting", "message": error.localizedDescription])
                } else {
                    emit(["event": "warning", "kind": error.kind, "message": error.localizedDescription])
                }
            },
            onFailure: { [weak self] error in
                guard let self else { return }
                self.disableSource(.speaker, kind: error.kind,
                    message: "スピーカーの音声入力を継続できませんでした: \(self.errorDetails(error))")
            }
        )
    }

    private func installAudioTap(
        on inputNode: AVAudioInputNode,
        bufferSize: AVAudioFrameCount,
        format: AVAudioFormat,
        block: @escaping AVAudioNodeTapBlock
    ) throws {
        var error: NSError?
        guard coosenpai_install_audio_tap(inputNode, bufferSize, format, block, &error) else {
            if let error {
                throw error
            }
            throw HearingError.audioTap
        }
    }

    private func emitReadyIfPossible(
        _ microphone: AVAuthorizationStatus,
        _ recognition: SFSpeechRecognizerAuthorizationStatus
    ) {
        guard !readySent, !isTerminal() else { return }
        let microphoneReady = !sources.contains(.microphone)
            || !isSourceActive(.microphone)
            || microphoneStarted
        let speakerReady = !sources.contains(.speaker)
            || !isSourceActive(.speaker)
            || speakerStarted
        guard microphoneReady && speakerReady else { return }
        readySent = true
        emit([
            "event": "ready",
            "locale": locale.identifier,
            "microphone": permissionName(microphone),
            "recognition": permissionName(recognition),
            "protocolVersion": 2,
            "inputGeneration": syncOnAudioProcessingQueue {
                sources.contains(.speaker) ? speakerInputGeneration : 1
            },
            "speakerIdentification": speakerIdentificationEnabled && speakerIdentifier != nil,
        ])
    }

    private func startRecognition(
        for source: AudioSource,
        inputFormat: AVAudioFormat,
        featureStartAudioTimeNanoseconds: UInt64
    ) -> Bool {
        guard !isTerminal(), isSourceActive(source) else { return false }
        let speakerSegmentStart = featureStartAudioTimeNanoseconds
        let generation: Int
        sourceLock.lock()
        guard !terminal,
              sourceAvailability.isActive(source),
              recognitionStates.currentGeneration(for: source) == nil else {
            sourceLock.unlock()
            return false
        }
        generation = recognitionStates.reserveGeneration(for: source)
        sourceLock.unlock()

        let diagnostic: (String) -> Void = { message in
            emitStderr(
                "speech source=\(source.rawValue) generation=\(generation) \(message)"
            )
        }
        let analysis = speechAnalysisFactory?(inputFormat)
            ?? engine.makeAnalysis(
                locale: locale,
                inputFormat: inputFormat,
                traceResults: false,
                diagnostic: diagnostic
            )
        let session = SpeechRecognitionSession(
            locale: locale,
            audio: SpeechAudioQueue(),
            analysis: analysis,
            scheduler: MainQueueSpeechDeadlineScheduler(),
            queue: DispatchQueue.main,
            startRecording: {},
            stopRecording: {},
            recordingInputFailure: { nil },
            onAutomaticStop: { _ in },
            emit: { [weak self] output in
                self?.audioProcessingQueue.async { [weak self] in
                    self?.handleSpeechOutput(
                        output,
                        source: source,
                        generation: generation
                    )
                }
            },
            diagnostic: { message in
                emitStderr(
                    "speech source=\(source.rawValue) generation=\(generation) \(message)"
                )
            }
        )

        sourceLock.lock()
        let sourceIsActiveAtRegistration = sourceAvailability.isActive(source)
        guard !terminal,
              sourceIsActiveAtRegistration,
              recognitionStates.isCurrentGeneration(source, generation) else {
            recognitionStates.retireGeneration(source: source, generation: generation)
            sourceLock.unlock()
            session.cancel()
            return false
        }
        let installed = recognitionStates.install(
            source: source,
            session: session,
            generation: generation,
            sourceIsActive: sourceIsActiveAtRegistration
        )
        guard installed else {
            recognitionStates.retireGeneration(source: source, generation: generation)
            sourceLock.unlock()
            session.cancel()
            return false
        }
        let shouldReportRequestFormat = reportedRequestFormats.insert(source).inserted
        sourceLock.unlock()
        if source == .speaker {
            speakerInputGenerationsByRecognitionGeneration[generation] = speakerInputGeneration
        }
        emitStderr(
            "recognition-segment-open source=\(source.rawValue) generation=\(generation) engine=\(engine.name)"
        )
        if shouldReportRequestFormat {
            emitStderr(
                "audio-format \(source.rawValue) recognition-input=\(audioFormatDescription(inputFormat))"
            )
        }
        if speakerIdentificationEnabled {
            speakerSegmentStarts[generation] = speakerSegmentStart
            speakerSegmentEnds[generation] = speakerSegmentStart
            speakerFeatureSpeechTimelines[generation] = SpeakerFeatureSpeechTimeline(
                featureStartAudioTimeNanoseconds: featureStartAudioTimeNanoseconds
            )
            speakerIdentifier?.beginSegment(
                generation: generation,
                sampleRate: inputFormat.sampleRate,
                audioStartNanoseconds: speakerSegmentStart
            )
        }
        emitRecognizing(source: source, generation: generation, text: "")
        session.start()
        return true
    }

    private func emitRecognizing(source: AudioSource, generation: Int, text: String) {
        sourceLock.lock()
        let sequence = recognitionStates.nextTranscriptSequence(source: source, generation: generation)
        sourceLock.unlock()
        guard let sequence else { return }
        emitTranscriptEvent([
            "event": "recognizing", "source": source.rawValue,
            "generation": generation, "sequence": sequence,
            "text": boundedPartialTranscript(text),
        ], source: source)
    }

    func handleSpeechOutput(
        _ output: SpeechOutput,
        source: AudioSource,
        generation: Int
    ) {
        guard isCurrentRecognitionSession(source: source, generation: generation) else {
            return
        }
        switch output {
        case let .partial(text):
            emitRecognizing(
                source: source,
                generation: generation,
                text: text.trimmingCharacters(in: .whitespacesAndNewlines)
            )
        case let .final(text, words):
            _ = recognitionStates.markSessionTerminal(source: source, generation: generation)
            completeRecognitionSession(
                for: source,
                generation: generation,
                outcome: .success(
                    text: text.trimmingCharacters(in: .whitespacesAndNewlines),
                    words: words
                )
            )
        case let .error(kind, message):
            sourceLock.lock()
            _ = recognitionStates.markSessionTerminal(source: source, generation: generation)
            let closeReason = recognitionStates.closeReason(for: source)
            sourceLock.unlock()
            if kind == "no-speech" {
                let restartDecision: RecognitionRestartDecision?
                if closeReason == .music {
                    restartDecision = nil
                } else {
                    recordNoSpeechRestart(for: source)
                    restartDecision = recordRecognitionRestart(for: source)
                }
                completeRecognitionSession(
                    for: source,
                    generation: generation,
                    outcome: .noSpeech
                )
                if let restartDecision, restartDecision.thresholdReached {
                    disableSource(
                        source,
                        kind: "recognition-" + source.rawValue,
                        message: "音声認識の再開が異常に繰り返されています: recentRestarts="
                            + String(restartDecision.recentCount)
                            + " windowSeconds=60"
                    )
                }
            } else {
                completeRecognitionSession(
                    for: source,
                    generation: generation,
                    outcome: .error(SpeechAnalysisFailure(kind: kind, message: message))
                )
            }
        case .closed:
            guard currentRecognitionLifecycle(for: source) == .cancelling else { return }
            _ = recognitionStates.markSessionTerminal(source: source, generation: generation)
            completeRecognitionSession(
                for: source,
                generation: generation,
                outcome: .cancelled
            )
        }
    }

    func completeRecognitionSession(
        for source: AudioSource,
        generation: Int,
        outcome: RecognitionSessionOutcome
    ) {
        if source == .speaker, speakerMusicGate?.decision == .pending {
            resolveSpeakerMusicGate(nil, token: speakerMusicGateToken)
        }
        let lifecycle: RecognitionSegmentLifecycle
        let timeoutWorkItem: DispatchWorkItem?
        let cancellationWorkItem: DispatchWorkItem?
        let vadWasSpeaking: Bool
        let segmentCloseReason: RecognitionSegmentCloseReason?
        let transcriptSequence: UInt64
        sourceLock.lock()
        guard !terminal,
              sourceAvailability.isActive(source),
              let currentLifecycle = recognitionStates.lifecycle(for: source),
              recognitionStates.isCurrentState(source, generation),
              let removedState = recognitionStates.remove(
                  source: source,
                  generation: generation
              )
        else {
            sourceLock.unlock()
            return
        }
        lifecycle = currentLifecycle
        vadWasSpeaking = voiceActivity[source]?.isSpeaking == true
        segmentCloseReason = removedState.closeReason
        transcriptSequence = removedState.transcriptSequence + 1
        timeoutWorkItem = recognitionTimeoutWorkItems.removeValue(forKey: source)
        cancellationWorkItem = recognitionCancellationWorkItems.removeValue(forKey: source)
        cancellationTimeoutRecoveryTrackers[source]?.reset()
        sourceLock.unlock()
        let inputGeneration: UInt64
        if source == .speaker {
            guard let recorded = speakerInputGenerationsByRecognitionGeneration.removeValue(
                forKey: generation
            ) else {
                preconditionFailure("speaker input generation is missing")
            }
            inputGeneration = recorded
        } else {
            inputGeneration = 1
        }

        timeoutWorkItem?.cancel()
        cancellationWorkItem?.cancel()
        appendedAudioDump?.close(source: source, generation: generation)
        let musicGateSuppressed = source == .speaker
            && speakerMusicGate?.decision == .suppress
        let terminalOutcome: RecognitionSessionOutcome
        if lifecycle == .cancelling {
            if case .success = outcome {
                terminalOutcome = outcome
            } else {
                terminalOutcome = .cancelled
            }
        } else {
            terminalOutcome = outcome
        }

        let trimSpeakerFeaturesToSpeechEnd = segmentCloseReason == .trailing
            || segmentCloseReason == .steadyNoise
        let featureSpeechDurationNanoseconds = trimSpeakerFeaturesToSpeechEnd
            ? speakerFeatureSpeechDurationNanoseconds(generation: generation) : nil
        let needsSegmentClose = lifecycle == .accepting || lifecycle == .terminal
        switch terminalOutcome {
        case let .success(text, words):
            let endReason = recognitionFinalEndReason(
                closeReason: segmentCloseReason,
                recognizerInitiated: needsSegmentClose,
                musicGateSuppressed: musicGateSuppressed
            )
            let ordinal = reserveTranscriptPublication(for: source)
            func emitSuccess(_ speakerIdentificationResult: SpeakerIdentificationResult?) {
                publishTranscriptInOrder(source: source, ordinal: ordinal) { [self] in
                    if needsSegmentClose {
                        emitRecognitionSegmentClose(
                            source: source,
                            generation: generation,
                            reason: musicGateSuppressed ? .music : .recognizerFinal
                        )
                    }
                    emitStderr(
                        "recognition-final-received source=\(source.rawValue) generation=\(generation) chars=\(text.count)"
                    )
                    let boundedText = boundedFinalTranscript(text)
                    if !boundedText.isEmpty {
                        if speakerIdentificationEnabled {
                            if let speakerIdentificationResult {
                                emitStderr(
                                    "speaker-identification result source=\(source.rawValue) "
                                        + "generation=\(generation) "
                                        + "status=\(speakerIdentificationResult.status.rawValue) "
                                        + "periods=\(speakerIdentificationResult.periods.count)"
                                )
                            } else {
                                emitStderr(
                                    "speaker-identification result source=\(source.rawValue) "
                                        + "generation=\(generation) status=missing"
                                )
                            }
                        }
                        var event: [String: Any] = [
                            "event": "final", "source": source.rawValue, "text": boundedText,
                            "generation": generation, "sequence": transcriptSequence,
                            "inputGeneration": inputGeneration, "endReason": endReason.rawValue,
                        ]
                        if let speakerIdentificationResult {
                            var fields = speakerEventFields(speakerIdentificationResult)
                            if var segments = fields["speakerSegments"] as? [[String: Any]] {
                                let offset = speakerIdentificationAudioOffsets[generation] ?? 0
                                let texts = speakerPeriodTexts(
                                    fullText: boundedText,
                                    words: words,
                                    periods: speakerIdentificationResult.periods,
                                    segmentAudioStartMilliseconds:
                                        speakerIdentificationResult.audioStartMilliseconds,
                                    recognitionAudioOffsetNanoseconds: offset,
                                    source: source,
                                    generation: generation
                                )
                                for (index, periodText) in texts.enumerated()
                                    where index < segments.count {
                                    segments[index]["text"] = periodText
                                }
                                fields["speakerSegments"] = segments
                            }
                            speakerRecognitionAudioEnds.removeValue(forKey: generation)
                            speakerIdentificationAudioOffsets.removeValue(forKey: generation)
                            event.merge(
                                fields,
                                uniquingKeysWith: { _, new in new }
                            )
                        }
                        let (boundedEvent, sentCorrectionCount) = boundedSpeakerCorrectionEvent(event)
                        if sentCorrectionCount > 0, let speakerIdentificationResult {
                            let corrections = Array(speakerIdentificationResult.corrections.prefix(sentCorrectionCount))
                            hearingEventOutput.emit(boundedEvent) { [self] in
                                speakerIdentifier?.markCorrectionsDelivered(corrections)
                            }
                        } else {
                            emit(boundedEvent)
                        }
                    } else {
                        emit(["event": "no-speech", "source": source.rawValue,
                              "generation": generation, "sequence": transcriptSequence])
                    }
                    emitRecognitionSessionFinished(
                        source: source,
                        generation: generation,
                        outcome: "success"
                    )
                }
            }
            let boundedText = boundedFinalTranscript(text)
            if speakerIdentificationEnabled && !boundedText.isEmpty {
                finishSpeakerIdentificationAsync(
                    generation: generation,
                    featureSpeechDurationNanoseconds: featureSpeechDurationNanoseconds
                ) { result in
                    self.audioProcessingQueue.async {
                        emitSuccess(result)
                    }
                }
            } else {
                if speakerIdentificationEnabled {
                    discardSpeakerIdentification(generation: generation)
                }
                emitSuccess(nil)
            }
        case .noSpeech:
            if speakerIdentificationEnabled {
                discardSpeakerIdentification(generation: generation)
            }
            emitTranscriptEvent(["event": "no-speech", "source": source.rawValue,
                  "generation": generation, "sequence": transcriptSequence], source: source)
            if needsSegmentClose {
                emitRecognitionSegmentClose(
                    source: source,
                    generation: generation,
                    reason: musicGateSuppressed ? .music : .noSpeech
                )
            }
            emitRecognitionSessionFinished(
                source: source,
                generation: generation,
                outcome: "noSpeech"
            )
        case let .error(error):
            let details = errorDetails(error)
            if speakerIdentificationEnabled {
                discardSpeakerIdentification(generation: generation)
            }
            if needsSegmentClose {
                emitRecognitionSegmentClose(
                    source: source,
                    generation: generation,
                    reason: musicGateSuppressed ? .music : .error
                )
            }
            emitRecognitionSessionFinished(
                source: source,
                generation: generation,
                outcome: "error",
                details: details
            )
            disableSource(
                source,
                kind: "recognition-\(source.rawValue)",
                message: "音声認識に失敗しました: \(details)"
            )
            return
        case .cancelled:
            if speakerIdentificationEnabled {
                discardSpeakerIdentification(generation: generation)
            }
            emitRecognitionSessionFinished(
                source: source,
                generation: generation,
                outcome: "cancelled"
            )
        }

        let rearmImmediately: Bool
        switch terminalOutcome {
        case .success:
            rearmImmediately = shouldRearmRecognitionImmediately(
                lifecycle: lifecycle,
                vadWasSpeaking: vadWasSpeaking,
                closeReason: segmentCloseReason
            )
        case .noSpeech, .error, .cancelled:
            rearmImmediately = false
        }

        let cooldownNanoseconds: UInt64
        switch terminalOutcome {
        case .noSpeech:
            cooldownNanoseconds = RecognitionRestartThrottle.minimumIntervalNanoseconds
        case .success, .error, .cancelled:
            cooldownNanoseconds = 0
        }
        finishCompletedRecognitionSegment(
            for: source,
            cooldownNanoseconds: cooldownNanoseconds,
            rearmImmediately: rearmImmediately,
            discardPendingAudio: musicGateSuppressed
        )
    }

    func speakerFeatureSpeechDurationNanoseconds(generation: Int) -> UInt64? {
        guard let source = sources.first,
              let speechEnd = voiceActivity[source]?.lastSpeechEndAudioTimeNanoseconds,
              let timeline = speakerFeatureSpeechTimelines[generation] else {
            return nil
        }
        return timeline.speechDurationNanoseconds(until: speechEnd)
    }

    private func finishSpeakerIdentificationAsync(
        generation: Int,
        featureSpeechDurationNanoseconds: UInt64? = nil,
        completion: @escaping (SpeakerIdentificationResult) -> Void
    ) {
        let start = speakerSegmentStarts[generation] ?? 0
        let end = max(speakerSegmentEnds[generation] ?? start &+ 1, start &+ 1)
        clearSpeakerIdentificationSegmentState(generation: generation)
        if let speakerIdentifier {
            speakerIdentifier.finishSegmentAsync(
                generation: generation,
                audioEndNanoseconds: end,
                featureSpeechDurationNanoseconds: featureSpeechDurationNanoseconds,
                completion: completion
            )
            return
        }
        completion(SpeakerIdentificationResult(
            segmentID: UUID().uuidString.lowercased(),
            audioStartMilliseconds: start / 1_000_000,
            audioEndMilliseconds: max(end / 1_000_000, start / 1_000_000 + 1),
            speakerID: nil,
            registryID: nil,
            status: .unavailable,
            periods: [],
            corrections: []
        ))
    }

    private func discardSpeakerIdentification(generation: Int) {
        speakerIdentifier?.cancel()
        clearSpeakerIdentificationGenerationState(generation: generation)
    }

    private func clearSpeakerIdentificationSegmentState(generation: Int) {
        speakerSegmentStarts.removeValue(forKey: generation)
        speakerSegmentEnds.removeValue(forKey: generation)
        speakerFeatureSpeechTimelines.removeValue(forKey: generation)
    }

    private func clearSpeakerIdentificationGenerationState(generation: Int) {
        clearSpeakerIdentificationSegmentState(generation: generation)
        speakerRecognitionAudioEnds.removeValue(forKey: generation)
        speakerIdentificationAudioOffsets.removeValue(forKey: generation)
    }

    private func speakerPeriodWordSeparator() -> String {
        switch locale.language.languageCode?.identifier {
        case "ja", "zh", "th", "lo", "km", "my": return ""
        default: return " "
        }
    }

    private func speakerPeriodTexts(
        fullText: String,
        words: [SpeechWordTiming],
        periods: [SpeakerIdentificationPeriod],
        segmentAudioStartMilliseconds: UInt64,
        recognitionAudioOffsetNanoseconds: UInt64,
        source: AudioSource,
        generation: Int
    ) -> [String] {
        guard !periods.isEmpty else { return [] }
        if words.isEmpty {
            emitStderr(
                "speaker-period-text source=\(source.rawValue) generation=\(generation) "
                    + "method=punctuation words=0 periods=\(periods.count)"
            )
            return splitTextAtPunctuation(
                fullText: fullText,
                periods: periods,
                segmentAudioStartMilliseconds: segmentAudioStartMilliseconds
            )
        }
        emitStderr(
            "speaker-period-text source=\(source.rawValue) generation=\(generation) "
                + "method=word-times words=\(words.count) periods=\(periods.count)"
        )
        let offsetSeconds = Double(recognitionAudioOffsetNanoseconds) / 1_000_000_000
        let relativeRanges = periods.map { period in
            (
                start: Double(period.audioStartMilliseconds - segmentAudioStartMilliseconds) / 1_000,
                end: Double(period.audioEndMilliseconds - segmentAudioStartMilliseconds) / 1_000
            )
        }
        var periodWords = periods.map { _ in [String]() }
        for word in words {
            let midpoint = word.start.seconds + word.duration.seconds / 2 - offsetSeconds
            var index = relativeRanges.count - 1
            for (candidate, range) in relativeRanges.enumerated() {
                if midpoint < range.end {
                    index = candidate
                    break
                }
            }
            periodWords[index].append(word.text)
        }
        let separator = speakerPeriodWordSeparator()
        return periodWords.map { wordsInPeriod in
            wordsInPeriod.reduce("") { prefix, word in
                guard let last = prefix.last, let first = word.first else {
                    return prefix + word
                }
                let boundary = last.isWhitespace || first.isWhitespace ? "" : separator
                return prefix + boundary + word
            }
            .trimmingCharacters(in: .whitespacesAndNewlines)
        }
    }

    private func splitTextAtPunctuation(
        fullText: String,
        periods: [SpeakerIdentificationPeriod],
        segmentAudioStartMilliseconds: UInt64
    ) -> [String] {
        let characters = Array(fullText)
        guard periods.count > 1, !characters.isEmpty else {
            return periods.map { _ in fullText }
        }
        let last = periods[periods.count - 1]
        let totalSeconds = Double(
            last.audioEndMilliseconds - segmentAudioStartMilliseconds
        ) / 1_000
        let punctuation: Set<Character> = ["。", "、", "！", "？", ".", ",", "!", "?"]
        var boundaries: [Int] = []
        for period in periods.dropLast() {
            let boundarySeconds = Double(
                period.audioEndMilliseconds - segmentAudioStartMilliseconds
            ) / 1_000
            let estimated = totalSeconds > 0
                ? Int((boundarySeconds / totalSeconds * Double(characters.count)).rounded())
                : 0
            let clamped = min(max(estimated, (boundaries.last ?? 0) + 1), characters.count)
            var split = clamped
            if !punctuation.contains(characters[clamped - 1]) {
                var best: Int?
                for offset in 1..<characters.count {
                    for candidate in [clamped - offset, clamped + offset] {
                        guard candidate > (boundaries.last ?? 0),
                              candidate <= characters.count,
                              punctuation.contains(characters[candidate - 1]) else {
                            continue
                        }
                        if best.map({ abs($0 - clamped) > offset }) ?? true {
                            best = candidate
                        }
                    }
                    if best != nil { break }
                }
                if let best { split = best }
            }
            boundaries.append(split)
        }
        var texts: [String] = []
        var start = 0
        for boundary in boundaries + [characters.count] {
            let piece = String(characters[start..<boundary])
                .trimmingCharacters(in: .whitespacesAndNewlines)
            texts.append(piece)
            start = boundary
        }
        return texts
    }

    private func isCurrentRecognitionSession(source: AudioSource, generation: Int) -> Bool {
        sourceLock.lock()
        let isCurrent = !terminal
            && sourceAvailability.isActive(source)
            && recognitionStates.isCurrentState(source, generation)
        sourceLock.unlock()
        return isCurrent
    }

    private func emitRecognitionSessionFinished(
        source: AudioSource,
        generation: Int,
        outcome: String,
        details: String? = nil
    ) {
        let suffix = details.map { " details=\($0)" } ?? ""
        emitStderr(
            "recognition-session-finished source=\(source.rawValue) generation=\(generation) outcome=\(outcome)\(suffix)"
        )
    }

    private func emitRecognitionSegmentClose(
        source: AudioSource,
        generation: Int,
        reason: RecognitionSegmentCloseReason
    ) {
        emitStderr(
            "recognition-segment-close source=\(source.rawValue) generation=\(generation) reason=\(reason.rawValue)"
        )
    }

    private func cancelRecognitionSession(
        _ session: SpeechRecognitionSession,
        for source: AudioSource,
        generation: Int,
        reason: RecognitionSessionCancelReason
    ) {
        emitStderr(
            "recognition-session-cancel source=\(source.rawValue) generation=\(generation) reason=\(reason.rawValue)"
        )
        session.cancel()
    }

    func stream(
        _ stream: SCStream,
        didOutputSampleBuffer sampleBuffer: CMSampleBuffer,
        of outputType: SCStreamOutputType
    ) {
        guard outputType == .audio, !isTerminal(), isSourceActive(.speaker) else { return }
        recordFirstAudioSample(for: .speaker)
        let frameCount = UInt64(CMSampleBufferGetNumSamples(sampleBuffer))
        do {
            let buffer = try pcmBuffer(from: sampleBuffer)
            processReceivedAudioBuffer(
                buffer,
                for: .speaker,
                frameCount: frameCount,
                appendTo: enqueuedAudioBufferAppendTarget(for: .speaker)
            )
        } catch {
            recordReceivedBuffer(for: .speaker, frameCount: frameCount, volume: nil)
            reportAudioConversionError(error, for: .speaker)
        }
    }

    func stream(_ stream: SCStream, didStopWithError error: Error) {
        let details = errorDetails(error)
        DispatchQueue.main.async { [weak self] in
            self?.disableSource(
                .speaker,
                kind: "screen-capture",
                message: "スピーカーの音声入力が停止しました: \(details)"
            )
        }
    }

    func cancel() {
        DispatchQueue.main.async { [weak self] in
            self?.close()
        }
    }

    private func errorDetails(_ error: Error) -> String {
        if let failure = error as? SpeechAnalysisFailure {
            return "kind=\(failure.kind) message=\(failure.message)"
        }
        let nsError = error as NSError
        return "domain=\(nsError.domain) code=\(nsError.code) description=\(nsError.localizedDescription)"
    }

    private func fail(_ kind: String, _ message: String) {
        guard !isTerminal() else { return }
        emit(["event": "error", "kind": kind, "message": message])
        close()
    }

    func disableSource(
        _ source: AudioSource, kind: String, message: String,
        inputGeneration: MicrophoneInputGeneration? = nil,
        completion: (() -> Void)? = nil,
        errorAlreadyEmitted: Bool = false
    ) {
        sourceLock.lock()
        let originGeneration = source == .microphone
            ? (inputGeneration ?? microphoneInputGeneration) : nil
        sourceLock.unlock()
        guard Thread.isMainThread else {
            // Never synchronously wait for main: teardown drains the audio queue.
            DispatchQueue.main.async { [weak self] in
                guard let self else { completion?(); return }
                self.disableSource(source, kind: kind, message: message,
                                   inputGeneration: originGeneration, completion: completion,
                                   errorAlreadyEmitted: errorAlreadyEmitted)
            }
            return
        }
        guard originGeneration?.isValid != false else { completion?(); return }
        let timeoutWorkItem: DispatchWorkItem?
        let cancellationWorkItem: DispatchWorkItem?
        let noActiveSources: Bool
        sourceLock.lock()
        guard !terminal, sourceAvailability.disable(source) else {
            pendingSourceDisables.remove(source)
            sourceLock.unlock()
            completion?()
            return
        }
        pendingSourceDisables.remove(source)
        if source == .microphone {
            debugDumpOnly = false
            debugDumpOnlyGeneration = nil
        }
        timeoutWorkItem = recognitionTimeoutWorkItems.removeValue(forKey: source)
        cancellationWorkItem = recognitionCancellationWorkItems.removeValue(forKey: source)
        noActiveSources = !sourceAvailability.hasActiveSource
        sourceLock.unlock()

        timeoutWorkItem?.cancel()
        cancellationWorkItem?.cancel()
        let earlySpeakerFailure = source == .speaker && [
            "system-audio-overflow", "system-audio-format", "system-audio-clock",
            "system-audio-permission", "system-audio-cleanup", "system-audio-no-audio",
        ].contains(kind)
        if earlySpeakerFailure && !errorAlreadyEmitted {
            hearingEventOutput.emit([
                "event": "error", "kind": kind,
                "message": "source=\(source.rawValue) \(message)",
            ])
        }
        stopDisabledSource(source, kind: kind, message: message,
                           noActiveSources: noActiveSources, completion: completion,
                           errorAlreadyEmitted: errorAlreadyEmitted || earlySpeakerFailure)
    }

    private func stopDisabledSource(
        _ source: AudioSource, kind: String, message: String,
        noActiveSources: Bool, completion: (() -> Void)?, errorAlreadyEmitted: Bool
    ) {
        dispatchPrecondition(condition: .onQueue(.main))
        if isTerminal() { completion?(); return }
        let stopping = DispatchGroup()
        switch source {
        case .microphone:
            debugInputPlayer?.stop()
            debugInputPlayer = nil
            stopMicrophoneInput()
        case .speaker:
            if let speakerAudioTap {
                stopping.enter()
                speakerAudioTap.stop(forLoadFailure: kind == "system-audio-overflow") { stopping.leave() }
            }
            if let speakerScreenCapture {
                stopping.enter()
                speakerScreenCapture.stop { stopping.leave() }
            }
            if !noActiveSources {
                speakerAudioTap = nil
                speakerScreenCapture = nil
            }
            speakerStarted = false
        }

        stopping.enter()
        audioProcessingQueue.async { [self] in
            let state = recognitionStates.resetInput(for: source)
            if source == .speaker, let generation = state?.generation {
                speakerInputGenerationsByRecognitionGeneration.removeValue(forKey: generation)
            }
            pendingDrainWorkItems[source]?.cancel()
            pendingDrainWorkItems.removeValue(forKey: source)
            if source == .microphone { wakeIdleMonitor.cancel() }
            voiceActivity[source]?.resetToWaiting()
            if source == .speaker {
                speakerMusicGate = nil
                speakerMusicGatePreRollCount = 0
            }
            if speakerIdentificationEnabled, let generation = state?.generation {
                discardSpeakerIdentification(generation: generation)
            }
            DispatchQueue.main.async { [self] in
                defer { stopping.leave() }
                guard !isTerminal() else { return }
                appendedAudioDump?.close(source: source)
                if let state,
                   !state.sessionTerminalArrived,
                   !state.sessionCancellationRequested {
                    cancelRecognitionSession(
                        state.session,
                        for: state.source,
                        generation: state.generation,
                        reason: .sourceDisabled
                    )
                }
                if !errorAlreadyEmitted {
                    emit([
                        "event": "error",
                        "kind": kind,
                        "message": "source=\(source.rawValue) \(message)",
                    ])
                }
                if noActiveSources {
                    emit([
                        "event": "error",
                        "kind": "no-input-source",
                        "message": "利用可能な音声入力源がありません",
                    ])
                    close()
                } else if let microphoneAuthorization,
                          let recognitionAuthorization {
                    emitReadyIfPossible(microphoneAuthorization, recognitionAuthorization)
                }
            }
        }
        if let completion {
            stopping.notify(queue: .main, execute: completion)
        }
    }

    private func close() {
        guard Thread.isMainThread else {
            DispatchQueue.main.async { [weak self] in self?.close() }
            return
        }
        statsTimer?.cancel()
        statsTimer = nil
        noBufferWarningTimer?.cancel()
        noBufferWarningTimer = nil
        sourceLock.lock()
        let recognitionTimeouts = Array(recognitionTimeoutWorkItems.values)
        recognitionTimeoutWorkItems.removeAll()
        let recognitionCancellations = Array(recognitionCancellationWorkItems.values)
        recognitionCancellationWorkItems.removeAll()
        guard !terminal else {
            sourceLock.unlock()
            for workItem in recognitionTimeouts { workItem.cancel() }
            for workItem in recognitionCancellations { workItem.cancel() }
            return
        }
        terminal = true
        debugDumpOnly = false
        debugDumpOnlyGeneration = nil
        sourceLock.unlock()
        for workItem in recognitionTimeouts { workItem.cancel() }
        for workItem in recognitionCancellations { workItem.cancel() }
        debugInputPlayer?.stop()
        debugInputPlayer = nil
        stopMicrophoneInput()
        let speakerCapture = speakerAudioTap
        speakerAudioTap = nil
        let screenCapture = speakerScreenCapture
        speakerScreenCapture = nil
        let closing = DispatchGroup()
        if let speakerCapture {
            closing.enter()
            speakerCapture.stop(forLoadFailure: false) { closing.leave() }
        } else if let screenCapture {
            closing.enter()
            screenCapture.stop { closing.leave() }
        }
        closing.enter()
        audioProcessingQueue.async { [self] in
            for source in AudioSource.allCases {
                pendingDrainWorkItems[source]?.cancel()
                pendingDrainWorkItems.removeValue(forKey: source)
                recognitionStates.clearPendingAndPreRoll(for: source)
                if source == .microphone { wakeIdleMonitor.cancel() }
                voiceActivity[source]?.resetToWaiting()
            }
            speakerMusicGate = nil
            speakerMusicGatePreRollCount = 0
            let states = recognitionStates.removeAll()
            speakerInputGenerationsByRecognitionGeneration.removeAll()
            if speakerIdentificationEnabled {
                for state in states {
                    discardSpeakerIdentification(generation: state.generation)
                }
            }
            DispatchQueue.main.async { [self] in
                for state in states
                    where !state.sessionTerminalArrived && !state.sessionCancellationRequested {
                    cancelRecognitionSession(
                        state.session,
                        for: state.source,
                        generation: state.generation,
                        reason: .sessionClosed
                    )
                }
                appendedAudioDump?.close()
                whenTranscriptsPublished { [self] in
                    hearingEventOutput.whenDrained {
                        DispatchQueue.main.async { [self] in
                            if let speakerIdentifier {
                                speakerIdentifier.shutdownAsync { closing.leave() }
                            } else {
                                closing.leave()
                            }
                        }
                    }
                }
            }
        }
        closing.notify(queue: .main) { self.emitClosedAndExit() }
    }

    private func emitClosedAndExit() {
        hearingDiagnosticOutput.finish { dropped in
            if dropped > 0 {
                emit([
                    "event": "warning", "kind": "diagnostic-output-dropped",
                    "message": "stderr の診断を破棄しました dropped=\(dropped)",
                ])
            }
            hearingEventOutput.finish(with: ["event": "closed"]) {
                fflush(stdout)
                exit(0)
            }
        }
    }

    private func isTerminal() -> Bool {
        sourceLock.lock()
        let terminal = self.terminal
        sourceLock.unlock()
        return terminal
    }

    private func isSourceActive(_ source: AudioSource) -> Bool {
        sourceLock.lock()
        let active = !terminal && sourceAvailability.isActive(source)
        sourceLock.unlock()
        return active
    }

    private func startDiagnostics() {
        guard statsTimer == nil else { return }
        let vad = VoiceActivityConfiguration.standard
        emitStderr(
            "audio-vad noiseFloorEmaRate=\(vad.noiseFloorAdaptationRate) noiseFloorMaxRisePerSecond=\(vad.maximumNoiseFloorRiseFractionPerSecond) startMultiplier=\(vad.startNoiseMultiplier) sustainMultiplier=\(vad.sustainNoiseMultiplier) minimumStartRms=\(vad.minimumStartRmsThreshold) maximumStartRms=\(vad.maximumStartRmsThreshold) minimumSustainRms=\(vad.minimumSustainRmsThreshold) maximumSustainRms=\(vad.maximumSustainRmsThreshold) movingWindowSeconds=\(Double(vad.movingRmsWindowNanoseconds) / 1_000_000_000) startAttackSeconds=\(Double(vad.startAttackNanoseconds) / 1_000_000_000) rearmQuietSeconds=\(Double(vad.rearmQuietNanoseconds) / 1_000_000_000) preRollSeconds=\(Double(vad.preRollNanoseconds) / 1_000_000_000) steadyNoiseWindowSeconds=\(Double(vad.steadyNoiseWindowNanoseconds) / 1_000_000_000) steadyNoiseDurationSeconds=\(Double(vad.steadyNoiseDurationNanoseconds) / 1_000_000_000) steadyNoiseMaxCV=\(vad.steadyNoiseMaximumCoefficientOfVariation) steadyNoiseMaxStartRatio=\(vad.steadyNoiseMaximumStartRatio) maximumSegmentSeconds=\(Double(vad.maximumSegmentNanoseconds) / 1_000_000_000) trailingSeconds=\(Double(vad.trailingNanoseconds) / 1_000_000_000) finalTimeoutSeconds=\(Double(recognitionFinalTimeoutNanoseconds) / 1_000_000_000)"
        )
        let statsTimer = DispatchSource.makeTimerSource(
            queue: DispatchQueue(label: "dev.nrslib.coosenpai.hearing.stats", qos: .utility)
        )
        statsTimer.schedule(deadline: .now() + .seconds(30), repeating: .seconds(30))
        statsTimer.setEventHandler { [weak self] in
            self?.emitAudioStats()
        }
        self.statsTimer = statsTimer
        statsTimer.resume()

        let noBufferWarningTimer = DispatchSource.makeTimerSource(
            queue: DispatchQueue(label: "dev.nrslib.coosenpai.hearing.stats-warning", qos: .utility)
        )
        noBufferWarningTimer.schedule(deadline: .now() + .seconds(10))
        noBufferWarningTimer.setEventHandler { [weak self] in
            self?.emitNoBufferWarning()
        }
        self.noBufferWarningTimer = noBufferWarningTimer
        noBufferWarningTimer.resume()
    }

    private func recordRecognitionRestart(
        for source: AudioSource
    ) -> RecognitionRestartDecision? {
        let now = monotonicNanoseconds()
        sourceLock.lock()
        guard !terminal, sourceAvailability.isActive(source) else {
            sourceLock.unlock()
            return nil
        }
        var tracker = restartTrackers[source, default: RecognitionRestartTracker()]
        let thresholdReached = tracker.recordRestart(at: now)
        let count = tracker.recentRestartCount
        restartTrackers[source] = tracker
        sourceLock.unlock()
        return RecognitionRestartDecision(
            recentCount: count,
            thresholdReached: thresholdReached
        )
    }

    private func endRecognition(
        for source: AudioSource,
        reason: RecognitionSegmentCloseReason
    ) {
        let state: RecognitionState<SpeechRecognitionSession>
        sourceLock.lock()
        guard !terminal,
              sourceAvailability.isActive(source),
              let generation = recognitionStates.currentGeneration(for: source),
              let endingState = recognitionStates.beginEnding(
                  source: source,
                  generation: generation,
                  reason: reason
              )
        else {
            sourceLock.unlock()
            return
        }
        state = endingState
        sourceLock.unlock()

        emitRecognitionSegmentClose(
            source: source,
            generation: generation,
            reason: reason
        )
        state.session.finish()
        emitStderr(
            "recognition-input-ended source=\(source.rawValue) generation=\(generation)"
        )

        let workItem = DispatchWorkItem { [weak self] in
            guard let self else { return }
            self.audioProcessingQueue.async { [weak self] in
                self?.cancelRecognitionAfterTimeout(
                    for: source,
                    generation: generation
                )
            }
        }
        sourceLock.lock()
        guard !terminal,
              sourceAvailability.isActive(source),
              recognitionStates.lifecycle(for: source) == .ending,
              recognitionStates.isCurrentState(source, generation) else {
            sourceLock.unlock()
            workItem.cancel()
            return
        }
        let previousWorkItem = recognitionTimeoutWorkItems.updateValue(workItem, forKey: source)
        sourceLock.unlock()
        previousWorkItem?.cancel()
        DispatchQueue.main.asyncAfter(
            deadline: .now() + .nanoseconds(Int(recognitionFinalTimeoutNanoseconds)),
            execute: workItem
        )
    }

    private func cancelRecognitionAfterTimeout(
        for source: AudioSource,
        generation: Int
    ) {
        let cancellationStartedAt = monotonicNanoseconds()
        let state: RecognitionState<SpeechRecognitionSession>
        sourceLock.lock()
        guard !terminal,
              sourceAvailability.isActive(source),
              let cancellingState = recognitionStates.beginCancelling(
                  source: source,
                  generation: generation
              )
        else {
            sourceLock.unlock()
            return
        }
        state = cancellingState
        recognitionTimeoutWorkItems.removeValue(forKey: source)
        sourceLock.unlock()

        emitStderr(
            "recognition-final-timeout source=\(source.rawValue) generation=\(generation)"
        )
        appendedAudioDump?.close(source: source, generation: generation)
        cancelRecognitionSession(
            state.session,
            for: source,
            generation: generation,
            reason: .finalTimeout
        )

        let cancellationDeadline = RecognitionCancellationDeadline(
            startedAt: cancellationStartedAt,
            timeoutNanoseconds: recognitionCancellationTimeoutNanoseconds
        )
        let cancellationWorkItem = DispatchWorkItem { [weak self] in
            guard let self else { return }
            self.audioProcessingQueue.async { [weak self] in
                self?.forceCancelRecognitionAfterTimeout(
                    for: source,
                    generation: generation,
                    stage: .cancellationTimeout
                )
            }
        }
        sourceLock.lock()
        guard !terminal,
              sourceAvailability.isActive(source),
              recognitionStates.lifecycle(for: source) == .cancelling,
              recognitionStates.isCurrentState(source, generation) else {
            sourceLock.unlock()
            cancellationWorkItem.cancel()
            return
        }
        let previousWorkItem = recognitionCancellationWorkItems.updateValue(
            cancellationWorkItem,
            forKey: source
        )
        sourceLock.unlock()
        previousWorkItem?.cancel()
        DispatchQueue.main.asyncAfter(
            deadline: .now() + .nanoseconds(
                cancellationDeadline.delayNanoseconds(from: monotonicNanoseconds())
            ),
            execute: cancellationWorkItem
        )
    }

    private func forceCancelRecognitionAfterTimeout(
        for source: AudioSource,
        generation: Int,
        stage: RecognitionCancellationTimeoutStage
    ) {
        let sessionTerminalArrived: Bool
        let debugInputHasEnded: Bool
        sourceLock.lock()
        guard !terminal,
              sourceAvailability.isActive(source),
              recognitionStates.lifecycle(for: source) == .cancelling,
              recognitionStates.isCurrentState(source, generation) else {
            sourceLock.unlock()
            return
        }
        sessionTerminalArrived = recognitionStates.sessionTerminalArrived(for: source)
        debugInputHasEnded = debugInputEnded
        if stage == .cancellationTimeout,
           !sessionTerminalArrived,
           !debugInputHasEnded {
            let graceWorkItem = DispatchWorkItem { [weak self] in
                guard let self else { return }
                self.audioProcessingQueue.async { [weak self] in
                    self?.forceCancelRecognitionAfterTimeout(
                        for: source,
                        generation: generation,
                        stage: .graceExpired
                    )
                }
            }
            let previousWorkItem = recognitionCancellationWorkItems.updateValue(
                graceWorkItem,
                forKey: source
            )
            sourceLock.unlock()
            previousWorkItem?.cancel()
            emitStderr(
                "recognition-cancellation-timeout source=\(source.rawValue) generation=\(generation) terminalArrived=false action=wait-for-terminal-handler graceSeconds=\(Double(recognitionCancellationGraceNanoseconds) / 1_000_000_000)"
            )
            DispatchQueue.main.asyncAfter(
                deadline: .now() + .nanoseconds(
                    Int(recognitionCancellationGraceNanoseconds)
                ),
                execute: graceWorkItem
            )
            return
        }
        recognitionCancellationWorkItems.removeValue(forKey: source)
        sourceLock.unlock()

        let action: String
        if sessionTerminalArrived {
            action = "wait-for-terminal-handler"
        } else if debugInputHasEnded {
            action = "recover-at-debug-eof"
        } else {
            action = "recover-after-grace"
        }
        emitStderr(
            "recognition-cancellation-timeout source=\(source.rawValue) generation=\(generation) terminalArrived=\(sessionTerminalArrived) action=\(action)"
        )
        guard !sessionTerminalArrived else { return }
        recoverRecognitionAfterCancellationTimeout(
            for: source,
            generation: generation
        )
    }

    private func recoverRecognitionAfterCancellationTimeout(
        for source: AudioSource,
        generation: Int
    ) {
        let timeoutWorkItem: DispatchWorkItem?
        let cancellationWorkItem: DispatchWorkItem?
        let recoveryCount: Int
        let shouldDisable: Bool
        sourceLock.lock()
        guard !terminal,
              sourceAvailability.isActive(source),
              let recoveredState = recognitionStates.recoverCancellationTimeout(
                  source: source,
                  generation: generation
              ) else {
            sourceLock.unlock()
            return
        }
        timeoutWorkItem = recognitionTimeoutWorkItems.removeValue(forKey: source)
        cancellationWorkItem = recognitionCancellationWorkItems.removeValue(
            forKey: source
        )
        var tracker = cancellationTimeoutRecoveryTrackers[
            source,
            default: RecognitionCancellationTimeoutRecoveryTracker(),
        ]
        shouldDisable = tracker.recordRecovery()
        recoveryCount = tracker.consecutiveRecoveries
        cancellationTimeoutRecoveryTrackers[source] = tracker
        sourceLock.unlock()

        if source == .speaker {
            speakerInputGenerationsByRecognitionGeneration.removeValue(forKey: generation)
        }

        timeoutWorkItem?.cancel()
        cancellationWorkItem?.cancel()
        if speakerIdentificationEnabled {
            discardSpeakerIdentification(generation: recoveredState.generation)
        }
        pendingDrainWorkItems[source]?.cancel()
        pendingDrainWorkItems.removeValue(forKey: source)
        recognitionStates.markPendingReady(for: source)
        recognitionStates.clearPendingAndPreRoll(for: source)
        voiceActivity[source]?.resetToWaiting()
        if source == .speaker {
            speakerMusicGate = nil
            speakerMusicGatePreRollCount = 0
        }
        appendedAudioDump?.close(source: source, generation: generation)
        emitRecognitionSessionFinished(
            source: source,
            generation: generation,
            outcome: "cancelled-timeout"
        )
        let recoveryAction = shouldDisable ? "disable-source" : "armed"
        emitStderr(
            "recognition-cancellation-recovered source=\(source.rawValue) generation=\(generation) consecutive=\(recoveryCount) action=\(recoveryAction)"
        )
        if shouldDisable {
            disableSource(
                source,
                kind: "recognition-\(source.rawValue)",
                message: "音声認識のキャンセルタイムアウトが連続しています: consecutive=\(recoveryCount)"
            )
        } else if isDebugInputEnded() {
            closeDebugInputIfFinished()
        }
    }

    private func finishCompletedRecognitionSegment(
        for source: AudioSource,
        cooldownNanoseconds: UInt64,
        rearmImmediately: Bool = false,
        discardPendingAudio: Bool
    ) {
        let now = monotonicNanoseconds()
        if var detector = voiceActivity[source] {
            detector.finishSegment(at: detector.audioTimeNanoseconds,
                rearmImmediately: rearmImmediately || discardPendingAudio)
            voiceActivity[source] = detector
        }
        _ = recognitionStates.takePreRoll(for: source)
        if discardPendingAudio {
            pendingDrainWorkItems[source]?.cancel()
            pendingDrainWorkItems.removeValue(forKey: source)
            recognitionStates.clearPendingAndPreRoll(for: source)
            recognitionStates.markPendingReady(for: source)
            speakerMusicGate = nil
            speakerMusicGatePreRollCount = 0
            closeDebugInputIfFinished()
            return
        }
        let action = recognitionStates.finishPendingSegment(
            for: source,
            cooldownNanoseconds: cooldownNanoseconds,
            at: now
        )
        switch action {
        case .none:
            closeDebugInputIfFinished()
            return
        case .drainNow:
            drainPendingAudio(for: source)
        case let .drainAfter(deadline):
            schedulePendingDrain(for: source, at: deadline)
        }
    }

    private func schedulePendingDrain(for source: AudioSource, at deadline: UInt64) {
        let workItem = DispatchWorkItem { [weak self] in
            guard let self else { return }
            self.audioProcessingQueue.async { [weak self] in
                guard let self,
                      !self.isTerminal(),
                      self.isSourceActive(source),
                      !self.recognitionStates.isPendingBlocked(
                          for: source,
                          at: monotonicNanoseconds()
                      )
                else {
                    return
                }
                self.drainPendingAudio(for: source)
            }
        }
        let previousWorkItem = pendingDrainWorkItems.updateValue(workItem, forKey: source)
        previousWorkItem?.cancel()
        let now = monotonicNanoseconds()
        let delay = deadline > now ? deadline - now : 0
        let delayNanoseconds = Int(min(delay, UInt64(Int.max)))
        DispatchQueue.main.asyncAfter(
            deadline: .now() + .nanoseconds(delayNanoseconds),
            execute: workItem
        )
    }

    private func drainPendingAudio(for source: AudioSource) {
        pendingDrainWorkItems[source]?.cancel()
        pendingDrainWorkItems.removeValue(forKey: source)
        guard isSourceActive(source) else {
            _ = recognitionStates.takePending(for: source)
            return
        }
        recognitionStates.markPendingReady(for: source)
        let pending = recognitionStates.takePending(for: source)
        guard !pending.isEmpty else {
            if isDebugInputEnded() { closeDebugInputIfFinished() }
            return
        }
        for audio in pending {
            processAudioBuffer(
                audio.buffer,
                for: source,
                rms: audio.rms,
                at: audio.timestamp
            )
        }
        if isDebugInputEnded() { finishDebugInputOnProcessingQueue() }
    }

    private func debugInputDidFinish(_ result: Result<Void, Error>) {
        audioProcessingQueue.async { [weak self] in
            guard let self else { return }
            switch result {
            case .success:
                self.sourceLock.lock()
                guard !self.terminal, self.sourceAvailability.isActive(.microphone) else {
                    self.sourceLock.unlock()
                    return
                }
                self.debugInputEnded = true
                self.sourceLock.unlock()
                self.finishDebugInputOnProcessingQueue()
            case let .failure(error):
                self.disableSource(
                    .microphone,
                    kind: "debug-input",
                    message: "デバッグ用 WAV の再生に失敗しました: \(self.errorDetails(error))"
                )
            }
        }
    }

    private func finishDebugInputOnProcessingQueue() {
        guard isSourceActive(.microphone) else { return }
        sourceLock.lock()
        let hasDebugDumpOnly = debugDumpOnly
        sourceLock.unlock()
        if hasDebugDumpOnly {
            finishDebugDumpOnlyInputOnProcessingQueue()
            return
        }

        let recognitionGeneration: Int?
        let recognitionLifecycle: RecognitionSegmentLifecycle?
        let recognitionSessionTerminalArrived: Bool
        let debugInputHasEnded: Bool
        sourceLock.lock()
        recognitionGeneration = recognitionStates.currentGeneration(for: .microphone)
        recognitionLifecycle = recognitionStates.lifecycle(for: .microphone)
        recognitionSessionTerminalArrived = recognitionStates.sessionTerminalArrived(
            for: .microphone
        )
        debugInputHasEnded = self.debugInputEnded
        sourceLock.unlock()
        let hasRecognition = recognitionGeneration != nil
        if debugInputHasEnded,
           let generation = recognitionGeneration,
           recognitionLifecycle == .cancelling,
           !recognitionSessionTerminalArrived {
            recoverRecognitionAfterCancellationTimeout(
                for: .microphone,
                generation: generation
            )
            closeDebugInputIfFinished()
            return
        }

        var detector = voiceActivity[
            .microphone,
            default: VoiceActivityDetector(configuration: .standard)
        ]
        let hasPendingAudio = recognitionStates.hasPendingAudio(for: .microphone)
        let hasPendingCooldown = recognitionStates.hasPendingCooldown(for: .microphone)
        if !hasRecognition && hasPendingAudio {
            switch detector.phase {
            case .finishing, .pending:
                detector.finishSegment(at: detector.audioTimeNanoseconds)
            case .waiting, .speaking, .rearming:
                break
            }
        }
        if !hasRecognition && hasPendingAudio && hasPendingCooldown {
            voiceActivity[.microphone] = detector
            recordVoiceActivity(for: .microphone, levels: detector.levels)
            closeDebugInputIfFinished()
            return
        }
        let forcedFinish = detector.forceFinish()
        if forcedFinish, !hasRecognition {
            detector.finishSegment(at: detector.audioTimeNanoseconds)
        }
        voiceActivity[.microphone] = detector
        recordVoiceActivity(for: .microphone, levels: detector.levels)
        if hasRecognition {
            endRecognition(for: .microphone, reason: .forced)
        } else if hasPendingAudio {
            drainPendingAudio(for: .microphone)
        }
        closeDebugInputIfFinished()
    }

    private func finishDebugDumpOnlyInputOnProcessingQueue() {
        let generation: Int?
        sourceLock.lock()
        generation = debugDumpOnlyGeneration
        debugDumpOnly = false
        debugDumpOnlyGeneration = nil
        sourceLock.unlock()
        guard let generation else {
            closeDebugInputIfFinished()
            return
        }
        appendedAudioDump?.close(source: .microphone, generation: generation)
        emitStderr(
            "audio-dump-segment-close source=microphone generation=\(generation) reason=eof"
        )
        closeDebugInputIfFinished()
    }

    private func closeDebugInputIfFinished() {
        let canClose: Bool
        sourceLock.lock()
        canClose = !terminal
            && debugInputEnded
            && sourceAvailability.isActive(.microphone)
            && recognitionStates.currentGeneration(for: .microphone) == nil
            && !debugDumpOnly
        sourceLock.unlock()
        guard canClose else { return }
        guard !recognitionStates.hasPendingAudio(for: .microphone),
              !recognitionStates.hasPendingCooldown(for: .microphone),
              !hasUnpublishedTranscripts(),
              isVoiceActivityArmedOrRearming(voiceActivity[.microphone]?.phase) else {
            return
        }
        close()
    }

    private func isVoiceActivityArmedOrRearming(
        _ phase: VoiceActivityPhase?
    ) -> Bool {
        guard let phase else { return true }
        switch phase {
        case .waiting, .rearming:
            return true
        case .speaking, .finishing, .pending:
            return false
        }
    }

    private func isDebugInputEnded() -> Bool {
        sourceLock.lock()
        let ended = debugInputEnded
        sourceLock.unlock()
        return ended
    }

    private func bufferPendingAudio(
        _ buffer: AVAudioPCMBuffer,
        for source: AudioSource,
        rms: Double,
        at timestamp: UInt64
    ) {
        guard let durationNanoseconds = audioDurationNanoseconds(for: buffer) else {
            disableSource(
                source,
                kind: "audio-format",
                message: "保留対象の音声バッファの時間を計算できません: \(audioFormatDescription(buffer.format))"
            )
            return
        }
        let result = recognitionStates.appendPending(
            PendingAudioBuffer(buffer: buffer, rms: rms, timestamp: timestamp),
            for: source,
            durationNanoseconds: durationNanoseconds
        )
        if case let .droppedOldest(count) = result {
            sourceLock.lock()
            let shouldReport = reportedPendingOverflows.insert(source).inserted
            sourceLock.unlock()
            if shouldReport {
                emitStderr(
                    "audio-stats-warning pending-overflow source=\(source.rawValue) droppedBuffers=\(count) capacitySeconds=\(Double(pendingAudioWindowCapacityNanoseconds) / 1_000_000_000)"
                )
            }
        } else if result == .rejected {
            emit([
                "event": "warning",
                "kind": "audio-pending",
                "message": "source=\(source.rawValue) 認識終了待ちの音声バッファを保持できませんでした: durationSeconds=\(Double(durationNanoseconds) / 1_000_000_000)",
            ])
            emitStderr(
                "audio-stats-warning pending-rejected source=\(source.rawValue) durationSeconds=\(Double(durationNanoseconds) / 1_000_000_000)"
            )
        }
    }

    private func reportAudioConversionError(_ error: Error, for source: AudioSource) {
        sourceLock.lock()
        let shouldReport = reportedAudioConversionErrors.insert(source).inserted
        sourceLock.unlock()
        let details = errorDetails(error)
        recordAudioInputFailure(
            for: source,
            kind: .conversion,
            message: "\(source.rawValue) の CMSampleBuffer を PCM に変換できませんでした: \(details)",
            shouldReport: shouldReport
        )
    }

    private func reportAudioMonoConversionError(
        _ error: Error, for source: AudioSource, generation: MicrophoneInputGeneration? = nil
    ) {
        sourceLock.lock()
        let shouldReport = reportedAudioMonoConversionErrors.insert(source).inserted
        sourceLock.unlock()
        let details = errorDetails(error)
        recordAudioInputFailure(
            for: source,
            kind: .conversion,
            message: "\(source.rawValue) の音声バッファを mono float32 に変換できませんでした: \(details)",
            shouldReport: shouldReport,
            generation: generation
        )
    }

    private func reportAudioBufferCopyError(
        _ error: Error, for source: AudioSource, generation: MicrophoneInputGeneration? = nil
    ) {
        sourceLock.lock()
        let shouldReport = reportedAudioBufferCopyErrors.insert(source).inserted
        sourceLock.unlock()
        let details = errorDetails(error)
        recordAudioInputFailure(
            for: source,
            kind: .bufferCopy,
            message: "\(source.rawValue) の音声バッファを複製できませんでした: \(details)",
            shouldReport: shouldReport,
            generation: generation
        )
    }

    private func reportAudioVolumeError(
        for source: AudioSource, format: AVAudioFormat,
        generation: MicrophoneInputGeneration? = nil
    ) {
        sourceLock.lock()
        let shouldReport = reportedAudioVolumeErrors.insert(source).inserted
        sourceLock.unlock()
        let description = audioFormatDescription(format)
        recordAudioInputFailure(
            for: source,
            kind: .format,
            message: "\(source.rawValue) の音声バッファから音量を計算できません: \(description)",
            shouldReport: shouldReport,
            generation: generation
        )
    }

    private func reportAudioScaleWarning(
        for source: AudioSource,
        peak: Double,
        format: AVAudioFormat,
        buffer: AVAudioPCMBuffer,
        summary: AudioSampleClampSummary
    ) {
        sourceLock.lock()
        let shouldReport = reportedAudioScaleWarnings.insert(source).inserted
        sourceLock.unlock()
        guard shouldReport else { return }

        var reasons: [String] = []
        if summary.nonFiniteCount > 0 { reasons.append("非有限サンプル") }
        if summary.outOfRangeCount > 0 || peak > 1 { reasons.append("範囲外サンプル") }
        let reason = reasons.joined(separator: "・")
        emitStderr(
            "audio-stats-warning audio-scale source=\(source.rawValue) peak=\(String(format: "%.4f", peak)) sampleCount=\(summary.sampleCount) clipped=\(summary.clippedSampleCount) clipRatio=\(String(format: "%.6f", summary.clippedSampleRatio)) outOfRange=\(summary.outOfRangeCount) nonFinite=\(summary.nonFiniteCount) \(reason) \(audioBufferLayoutDescription(buffer, format: format)); append前に[-1,1]へclamp"
        )
    }

    private func recordAudioInputFailure(
        for source: AudioSource,
        kind: ContinuingAudioInputFailureKind,
        message: String,
        shouldReport: Bool,
        generation: MicrophoneInputGeneration? = nil
    ) {
        let failureCount: Int
        let shouldDisable: Bool
        sourceLock.lock()
        guard generation?.isValid != false, !terminal, sourceAvailability.isActive(source) else {
            sourceLock.unlock()
            return
        }
        var tracker = audioInputFailureTrackers[
            source,
            default: AudioInputFailureTracker(),
        ]
        let thresholdReached = tracker.recordFailure()
        failureCount = tracker.consecutiveFailures
        audioInputFailureTrackers[source] = tracker
        shouldDisable = thresholdReached && !pendingSourceDisables.contains(source)
        if shouldDisable {
            pendingSourceDisables.insert(source)
        }
        sourceLock.unlock()

        if shouldReport {
            emit(kind.event(message: message))
        }
        guard shouldDisable else { return }
        let disableMessage = "\(message) 連続失敗数=\(failureCount) 閾値=\(AudioInputFailureTracker.maximumConsecutiveFailures)"
        DispatchQueue.main.async { [weak self] in
            guard generation?.isValid != false else { return }
            self?.disableSource(
                source,
                kind: "audio-input-failure",
                message: disableMessage,
                inputGeneration: generation
            )
        }
    }

    private func recordAudioInputSuccess(for source: AudioSource) {
        sourceLock.lock()
        guard !terminal, sourceAvailability.isActive(source) else {
            sourceLock.unlock()
            return
        }
        var tracker = audioInputFailureTrackers[
            source,
            default: AudioInputFailureTracker(),
        ]
        tracker.recordSuccessfulBuffer()
        audioInputFailureTrackers[source] = tracker
        sourceLock.unlock()
    }

    private func enqueuedAudioBufferAppendTarget(
        for source: AudioSource
    ) -> EnqueuedAudioBufferAppendTarget {
        EnqueuedAudioBufferAppendTarget { [weak self] buffer, rms in
            self?.enqueue(buffer, for: source, rms: rms)
        }
    }

    private func receive(_ buffer: AVAudioPCMBuffer, for source: AudioSource) {
        guard !isTerminal(), isSourceActive(source) else { return }
        processReceivedAudioBuffer(
            buffer,
            for: source,
            frameCount: UInt64(buffer.frameLength),
            appendTo: enqueuedAudioBufferAppendTarget(for: source)
        )
    }

    private func receiveSpeakerCapturedBuffer(_ captured: SpeakerCapturedBuffer) {
        guard let pool = speakerBufferPool else {
            preconditionFailure("speaker buffer pool is missing")
        }
        let admission = speakerProcessingLoad.reserve()
        if admission != .accepted {
            reportSpeakerProcessingLoad(force: admission == .stopRequired)
            if admission == .stopRequired {
                DispatchQueue.main.async { [weak self] in
                    self?.disableSource(.speaker, kind: "system-audio-overflow",
                        message: "スピーカー音声の前処理が追いつかず、バッファが上限に達しました")
                }
            }
            return
        }
        reportSpeakerProcessingLoad(force: false)
        guard let owned = pool.take() else {
            preconditionFailure("speaker buffer pool exhausted before admission limit")
        }
        do {
            try copyAudioBuffer(captured.buffer, into: owned)
        } catch {
            pool.put(owned)
            finishSpeakerCapturedBuffer()
            reportAudioBufferCopyError(error, for: .speaker)
            return
        }
        let timestamp = captured.timestamp
        audioProcessingQueue.async { [weak self] in
            guard let self else { pool.put(owned); return }
            defer {
                pool.put(owned)
                self.finishSpeakerCapturedBuffer()
            }
            guard !self.isTerminal(), self.isSourceActive(.speaker) else { return }
            var prepared: (buffer: AVAudioPCMBuffer, rms: Double)?
            self.processReceivedAudioBuffer(
                owned, for: .speaker, frameCount: UInt64(owned.frameLength),
                ownership: owned.format.channelCount == 1 ? .borrowed : .owned,
                appendTo: EnqueuedAudioBufferAppendTarget { buffer, rms in
                    prepared = (buffer, rms)
                }
            )
            if let prepared {
                self.processAudioBuffer(prepared.buffer, for: .speaker,
                    rms: prepared.rms, at: timestamp)
            }
        }
    }

    private func prepareSpeakerBuffers(format: AVAudioFormat, capacity: SpeakerBufferCapacity) throws {
        guard let pool = SpeakerBufferPool(format: format, capacity: capacity) else {
            throw SpeakerAudioTapError.allocation
        }
        speakerBufferPool = pool
        speakerProcessingLoad.configure(maximumPending: Int(capacity.slotCount))
    }

    private func reportSpeakerProcessingLoad(force: Bool) {
        guard let snapshot = speakerProcessingLoad.snapshotIfDue(force: force) else { return }
        let output = hearingEventOutput.snapshot()
        emitSpeakerLoadDiagnostic("speaker-processing-load queue-depth=\(snapshot.pending) "
            + "max-queue-depth=\(snapshot.peak) rejected=\(snapshot.rejected) "
            + "output-pending=\(output.pending) max-output-pending=\(output.peak) "
            + "output-rejected=\(output.rejected)", via: emitStderr)
    }

    private func finishSpeakerCapturedBuffer() {
        speakerProcessingLoad.finish()
    }

    func processReceivedAudioBuffer(
        _ buffer: AVAudioPCMBuffer,
        for source: AudioSource,
        frameCount: UInt64,
        generation: MicrophoneInputGeneration? = nil,
        ownership: ReceivedAudioBufferOwnership = .borrowed,
        appendTo target: AudioBufferAppendTarget
    ) {
        guard !isTerminal(), isSourceActive(source) else { return }
        let processed: ReceivedAudioBufferProcessingResult
        do {
            processed = try ReceivedAudioBufferProcessor.processReceivedAudioBuffer(
                buffer,
                mixing: source == .speaker && speakerBackend == .processTap
                    && !speakerDevices.isEmpty && buffer.format.channelCount > 1
                    ? .volumeWeighted : .average,
                ownership: ownership,
                appendTo: target
            )
        } catch let error as ReceivedAudioBufferProcessingError {
            switch error {
            case let .copy(error):
                recordReceivedBuffer(for: source, frameCount: frameCount, volume: nil)
                reportAudioBufferCopyError(error, for: source, generation: generation)
            case let .normalization(error):
                recordReceivedBuffer(for: source, frameCount: frameCount, volume: nil)
                reportAudioMonoConversionError(error, for: source, generation: generation)
            case let .volumeUnavailable(format):
                recordReceivedBuffer(for: source, frameCount: frameCount, volume: nil)
                reportAudioVolumeError(for: source, format: format, generation: generation)
            }
            return
        } catch {
            recordReceivedBuffer(for: source, frameCount: frameCount, volume: nil)
            reportAudioVolumeError(for: source, format: buffer.format, generation: generation)
            return
        }
        reportReceivedFormat(processed.receivedFormat, for: source)
        if processed.rawVolume.peak > 1 || processed.clampSummary.hasAnomaly {
            reportAudioScaleWarning(
                for: source,
                peak: processed.rawVolume.peak,
                format: processed.buffer.format,
                buffer: processed.buffer,
                summary: processed.clampSummary
            )
        }
        recordAudioInputSuccess(for: source)
        recordReceivedBuffer(
            for: source,
            frameCount: frameCount,
            volume: processed.rawVolume
        )
        guard processed.clampedVolume != nil else {
            reportAudioVolumeError(for: source, format: processed.buffer.format, generation: generation)
            return
        }
    }

    private func enqueue(_ buffer: AVAudioPCMBuffer, for source: AudioSource, rms: Double) {
        enqueue(buffer, for: source, rms: rms, at: monotonicNanoseconds())
    }

    private func enqueue(_ buffer: AVAudioPCMBuffer, for source: AudioSource, rms: Double, at timestamp: UInt64) {
        audioProcessingQueue.async { [weak self] in
            self?.processAudioBuffer(buffer, for: source, rms: rms, at: timestamp)
        }
    }

    private func reportReceivedFormat(_ format: AVAudioFormat, for source: AudioSource) {
        sourceLock.lock()
        let shouldReport = reportedReceivedFormats.insert(source).inserted
        sourceLock.unlock()
        guard shouldReport else { return }
        emitStderr("audio-format \(source.rawValue) received=\(audioFormatDescription(format))")
    }

    func processAudioBuffer(
        _ buffer: AVAudioPCMBuffer,
        for source: AudioSource,
        rms: Double,
        at timestamp: UInt64
    ) {
        guard !isTerminal(), isSourceActive(source) else { return }
        guard let durationNanoseconds = audioDurationNanoseconds(for: buffer) else {
            disableSource(
                source,
                kind: "audio-format",
                message: "音声バッファの時間を計算できません: \(audioFormatDescription(buffer.format))"
            )
            return
        }
        if isDebugDumpOnly(source) {
            appendDebugDumpOnly(buffer, for: source)
            return
        }

        if source == .speaker, let gate = speakerMusicGate {
            switch gate.decision {
            case .pending where gate.closeReason != nil:
                bufferPendingAudio(buffer, for: source, rms: rms, at: timestamp)
                return
            case .suppress:
                return
            case .pending, .pass:
                break
            }
        }

        if let lifecycle = currentRecognitionLifecycle(for: source) {
            switch lifecycle {
            case .accepting:
                break
            case .ending, .terminal, .cancelling:
                bufferPendingAudio(buffer, for: source, rms: rms, at: timestamp)
                return
            }
        }

        if recognitionStates.hasPendingCooldown(for: source) {
            if recognitionStates.isPendingBlocked(for: source, at: timestamp) {
                bufferPendingAudio(buffer, for: source, rms: rms, at: timestamp)
                return
            }
            recognitionStates.markPendingReady(for: source)
            drainPendingAudio(for: source)
            guard !isTerminal(), isSourceActive(source) else { return }
            processAudioBuffer(buffer, for: source, rms: rms, at: timestamp)
            return
        }

        guard let audioStartNanoseconds = voiceActivity[source]?.audioTimeNanoseconds else {
            preconditionFailure("voice activity state is missing for \(source.rawValue)")
        }
        let action = observeVoiceActivity(
            rms: rms,
            durationNanoseconds: durationNanoseconds,
            for: source
        )
        if source == .microphone,
           let generation = wakeIdleMonitor.observe(
               isSustainedSpeech: voiceActivity[source]?.isSustainedSpeech == true,
               durationNanoseconds: durationNanoseconds,
               action: action
           ) {
            emit(["event": "idle", "source": source.rawValue, "generation": generation])
        }
        switch action {
        case .wait:
            recordPreRollAudio(buffer, for: source, rms: rms, at: timestamp)
            return
        case .start:
            let preRoll = takePreRollAudio(for: source)
            guard let startTimes = speakerIdentificationAudioStart(
                source: source,
                preRoll: preRoll,
                currentAudioStartNanoseconds: audioStartNanoseconds
            ) else {
                disableSource(source, kind: "audio-format", message: "音紋の取得時刻を計算できません")
                return
            }
            guard startRecognition(
                for: source,
                inputFormat: buffer.format,
                featureStartAudioTimeNanoseconds: startTimes
            ) else {
                guard isSourceActive(source) else { return }
                voiceActivity[source]?.deferCurrentSegment()
                for audio in preRoll {
                    bufferPendingAudio(
                        audio.buffer,
                        for: source,
                        rms: audio.rms,
                        at: audio.timestamp
                    )
                }
                bufferPendingAudio(buffer, for: source, rms: rms, at: timestamp)
                return
            }
            let current = PendingAudioBuffer(
                buffer: buffer,
                rms: rms,
                timestamp: timestamp
            )
            if source == .speaker,
               startSpeakerMusicGate(preRoll: preRoll, current: current) {
                return
            }
            appendSegmentBuffers(
                preRoll + [current],
                for: source,
                firstSpeakerIdentificationIndex: preRoll.count
            )
        case .append:
            if source == .speaker,
               appendToSpeakerMusicGateIfPending(
                   buffer,
                   rms: rms,
                   timestamp: timestamp,
                   durationNanoseconds: durationNanoseconds
               ) {
                return
            }
            guard append(buffer, for: source, identifySpeaker: true) else {
                if isSourceActive(source) {
                    bufferPendingAudio(buffer, for: source, rms: rms, at: timestamp)
                }
                return
            }
        case let .appendAndFinish(reason):
            let closeReason = recognitionCloseReason(for: reason)
            if source == .speaker,
               appendToSpeakerMusicGateIfPending(
                   buffer,
                   rms: rms,
                   timestamp: timestamp,
                   durationNanoseconds: durationNanoseconds
               ) {
                speakerMusicGate?.requestClose(reason: closeReason)
                return
            }
            guard append(buffer, for: source, identifySpeaker: true) else {
                if isSourceActive(source) {
                    bufferPendingAudio(buffer, for: source, rms: rms, at: timestamp)
                }
                return
            }
            endRecognition(for: source, reason: closeReason)
        case .bufferForNextSegment:
            bufferPendingAudio(buffer, for: source, rms: rms, at: timestamp)
        }
    }

    private func currentRecognitionLifecycle(
        for source: AudioSource
    ) -> RecognitionSegmentLifecycle? {
        sourceLock.lock()
        let lifecycle = recognitionStates.lifecycle(for: source)
        sourceLock.unlock()
        return lifecycle
    }

    private func recordPreRollAudio(
        _ buffer: AVAudioPCMBuffer,
        for source: AudioSource,
        rms: Double,
        at timestamp: UInt64
    ) {
        guard let durationNanoseconds = audioDurationNanoseconds(for: buffer) else {
            disableSource(
                source,
                kind: "audio-format",
                message: "プリロール対象の音声バッファの時間を計算できません: \(audioFormatDescription(buffer.format))"
            )
            return
        }
        recognitionStates.appendPreRoll(
            PendingAudioBuffer(buffer: buffer, rms: rms, timestamp: timestamp),
            for: source,
            durationNanoseconds: durationNanoseconds
        )
    }

    private func takePreRollAudio(for source: AudioSource) -> [PendingAudioBuffer] {
        recognitionStates.takePreRoll(for: source)
    }

    private func appendSegmentBuffers(
        _ buffers: [PendingAudioBuffer],
        for source: AudioSource,
        firstSpeakerIdentificationIndex: Int? = nil
    ) {
        for index in buffers.indices {
            let audio = buffers[index]
            let identifySpeaker = source != .speaker
                || firstSpeakerIdentificationIndex.map { index >= $0 } ?? true
            guard append(audio.buffer, for: source, identifySpeaker: identifySpeaker) else {
                guard isSourceActive(source) else { return }
                for pendingAudio in buffers[index...] {
                    bufferPendingAudio(
                        pendingAudio.buffer,
                        for: source,
                        rms: pendingAudio.rms,
                        at: pendingAudio.timestamp
                    )
                }
                return
            }
        }
    }

    private func startSpeakerMusicGate(
        preRoll: [PendingAudioBuffer],
        current: PendingAudioBuffer
    ) -> Bool {
        guard !speakerMusicGateDisabled else { return false }
        speakerMusicGateToken += 1
        let token = speakerMusicGateToken
        let buffers = preRoll + [current]
        speakerMusicGatePreRollCount = preRoll.count
        var durations: [UInt64] = []
        for audio in buffers {
            guard let durationNanoseconds = audioDurationNanoseconds(for: audio.buffer) else {
                disableSpeakerMusicGate(
                    SoundAnalysisMusicClassifierError.audioDurationUnavailable
                )
                return false
            }
            durations.append(durationNanoseconds)
        }

        let gate: SpeakerMusicGateSegment
        if speakerMusicGateForTesting {
            gate = SpeakerMusicGateSegment(forTesting: ())
        } else {
            do {
                gate = try SpeakerMusicGateSegment(
                    format: current.buffer.format,
                    onClassification: { [weak self] classification in
                        guard let self else { return }
                        self.audioProcessingQueue.async { [weak self] in
                            self?.resolveSpeakerMusicGate(classification, token: token)
                        }
                    },
                    onFailure: { [weak self] error in
                        guard let self else { return }
                        self.audioProcessingQueue.async { [weak self] in
                            self?.handleSpeakerMusicGateFailure(error, token: token)
                        }
                    },
                    onComplete: { [weak self] in
                        guard let self else { return }
                        self.audioProcessingQueue.async { [weak self] in
                            self?.resolveSpeakerMusicGate(nil, token: token)
                        }
                    }
                )
            } catch {
                disableSpeakerMusicGate(error)
                return false
            }
        }

        speakerMusicGate = gate
        for index in buffers.indices {
            gate.append(buffers[index], durationNanoseconds: durations[index])
        }
        return true
    }

    private func appendToSpeakerMusicGateIfPending(
        _ buffer: AVAudioPCMBuffer,
        rms: Double,
        timestamp: UInt64,
        durationNanoseconds: UInt64
    ) -> Bool {
        guard let gate = speakerMusicGate,
              gate.decision == .pending,
              gate.closeReason == nil else {
            return false
        }
        gate.append(
            PendingAudioBuffer(buffer: buffer, rms: rms, timestamp: timestamp),
            durationNanoseconds: durationNanoseconds
        )
        return true
    }

    private func handleSpeakerMusicGateFailure(_ error: Error, token: Int) {
        guard speakerMusicGateToken == token,
              speakerMusicGate?.decision == .pending else {
            return
        }
        disableSpeakerMusicGate(error)
        resolveSpeakerMusicGate(nil, token: token)
    }

    private func disableSpeakerMusicGate(_ error: Error) {
        guard !speakerMusicGateDisabled else { return }
        speakerMusicGateDisabled = true
        emitStderr(
            "music-gate disabled source=speaker reason=\(errorDetails(error))"
        )
    }

    func resolveSpeakerMusicGate(
        _ classification: SpeakerMusicClassification?,
        token: Int
    ) {
        guard speakerMusicGateToken == token,
              let gate = speakerMusicGate,
              gate.decision == .pending else {
            return
        }
        let decision = gate.resolve(classification)
        if let classification {
            emitStderr(
                "music-gate classification source=speaker music-confidence="
                    + String(format: "%.4f", classification.musicConfidence)
                    + " speech-confidence="
                    + String(format: "%.4f", classification.speechConfidence)
                    + " decision=\(decision.rawValue)"
                    + " music-threshold=\(String(format: "%.4f", speakerMusicGateMusicConfidenceThreshold))"
                    + " speech-threshold=\(String(format: "%.4f", speakerMusicGateSpeechConfidenceThreshold))"
            )
        } else {
            emitStderr(
                "music-gate classification source=speaker music-confidence=unavailable speech-confidence=unavailable decision=pass reason=no-result"
            )
        }
        let buffered = gate.takeBufferedAudio()
        let closeReason = gate.closeReason
        switch decision {
        case .pending:
            return
        case .pass:
            speakerMusicGate = nil
            let firstSpeakerIdentificationIndex = speakerMusicGatePreRollCount
            speakerMusicGatePreRollCount = 0
            appendSegmentBuffers(
                buffered,
                for: .speaker,
                firstSpeakerIdentificationIndex: firstSpeakerIdentificationIndex
            )
            if let closeReason {
                endRecognition(for: .speaker, reason: closeReason)
            }
        case .suppress:
            speakerMusicGatePreRollCount = 0
            endRecognition(for: .speaker, reason: .music)
        }
    }

    func currentSpeakerMusicGateDecision() -> SpeakerMusicGateDecision? {
        speakerMusicGate?.decision
    }

    private func recognitionCloseReason(
        for reason: VoiceActivityFinishReason
    ) -> RecognitionSegmentCloseReason {
        switch reason {
        case .trailing:
            return .trailing
        case .maximum:
            return .max
        case .steadyNoise:
            return .steadyNoise
        }
    }

    private func isDebugDumpOnly(_ source: AudioSource) -> Bool {
        sourceLock.lock()
        let active = source == .microphone
            && debugDumpOnly
            && debugDumpOnlyGeneration != nil
        sourceLock.unlock()
        return active
    }

    private func appendDebugDumpOnly(_ buffer: AVAudioPCMBuffer, for source: AudioSource) {
        let formatDescription = audioFormatDescription(buffer.format)
        guard let appendedAudioDump else {
            disableSource(
                source,
                kind: "debug-dump-source",
                message: "追加音声ダンプが利用できません"
            )
            return
        }
        let generation: Int
        let shouldReportFormat: Bool
        sourceLock.lock()
        guard !terminal,
              sourceAvailability.isActive(source),
              let debugDumpOnlyGeneration else {
            sourceLock.unlock()
            return
        }
        generation = debugDumpOnlyGeneration
        shouldReportFormat = reportedAppendFormats.insert(source).inserted
        switch source {
        case .microphone:
            microphoneStats.recordAppend()
        case .speaker:
            speakerStats.recordAppend()
        }
        sourceLock.unlock()

        do {
            try appendedAudioDump.append(
                buffer,
                source: source,
                generation: generation
            )
        } catch {
            disableSource(
                source,
                kind: "debug-dump-source",
                message: "追加音声ダンプに失敗しました: \(errorDetails(error))"
            )
            return
        }
        if shouldReportFormat {
            emitStderr("audio-format \(source.rawValue) append=\(formatDescription)")
        }
    }

    private func observeVoiceActivity(
        rms: Double,
        durationNanoseconds: UInt64,
        for source: AudioSource
    ) -> VoiceActivityAction {
        var detector = voiceActivity[
            source,
            default: VoiceActivityDetector(configuration: .standard)
        ]
        let action = detector.observeSamples(rms: rms, durationNanoseconds: durationNanoseconds)
        voiceActivity[source] = detector
        recordVoiceActivity(for: source, levels: detector.levels)
        return action
    }

    private func recordReceivedBuffer(
        for source: AudioSource,
        frameCount: UInt64,
        volume: AudioVolumeMeasurement?
    ) {
        sourceLock.lock()
        defer { sourceLock.unlock() }
        guard !terminal else { return }
        switch source {
        case .microphone:
            microphoneStats.recordBuffer(frameCount: frameCount)
            if let volume { microphoneStats.recordVolume(volume) }
        case .speaker:
            speakerStats.recordBuffer(frameCount: frameCount)
            if let volume { speakerStats.recordVolume(volume) }
        }
    }

    private func recordNoSpeechRestart(for source: AudioSource) {
        sourceLock.lock()
        defer { sourceLock.unlock() }
        guard !terminal, sourceAvailability.isActive(source) else { return }
        switch source {
        case .microphone:
            microphoneStats.recordNoSpeechRestart()
        case .speaker:
            speakerStats.recordNoSpeechRestart()
        }
    }

    private func recordVoiceActivity(for source: AudioSource, levels: VoiceActivityLevels) {
        sourceLock.lock()
        defer { sourceLock.unlock() }
        guard !terminal, sourceAvailability.isActive(source) else { return }
        switch source {
        case .microphone:
            microphoneStats.recordVoiceActivity(
                noiseFloorRms: levels.noiseFloorRms,
                startRmsThreshold: levels.startRmsThreshold,
                sustainRmsThreshold: levels.sustainRmsThreshold
            )
        case .speaker:
            speakerStats.recordVoiceActivity(
                noiseFloorRms: levels.noiseFloorRms,
                startRmsThreshold: levels.startRmsThreshold,
                sustainRmsThreshold: levels.sustainRmsThreshold
            )
        }
    }

    @discardableResult
    private func append(
        _ buffer: AVAudioPCMBuffer,
        for source: AudioSource,
        identifySpeaker: Bool
    ) -> Bool {
        let formatDescription = audioFormatDescription(buffer.format)
        let appendedAudioDump: AppendedAudioDump?
        if debugDumpAppendedPath != nil {
            guard let dump = self.appendedAudioDump else {
                disableSource(
                    source,
                    kind: "debug-dump-source",
                    message: "追加音声ダンプが利用できません"
                )
                return false
            }
            appendedAudioDump = dump
        } else {
            appendedAudioDump = nil
        }
        let generation: Int
        sourceLock.lock()
        guard !terminal,
              sourceAvailability.isActive(source),
              recognitionStates.acceptsAudio(for: source),
              let session = recognitionStates.currentSession(for: source),
              let currentGeneration = recognitionStates.currentGeneration(for: source)
        else {
            sourceLock.unlock()
            return false
        }
        generation = currentGeneration
        let shouldReportFormat = reportedAppendFormats.insert(source).inserted
        sourceLock.unlock()
        session.append(buffer)
        if speakerIdentificationEnabled {
            let duration = audioDurationNanoseconds(for: buffer)
            if identifySpeaker {
                if speakerIdentificationAudioOffsets[generation] == nil {
                    speakerIdentificationAudioOffsets[generation] =
                        speakerRecognitionAudioEnds[generation] ?? 0
                }
                speakerIdentifier?.append(buffer, generation: generation)
                if let duration {
                    let previousEnd = speakerSegmentEnds[generation]
                        ?? speakerSegmentStarts[generation]
                        ?? 0
                    speakerSegmentEnds[generation] = previousEnd &+ duration
                }
            }
            if let duration {
                speakerRecognitionAudioEnds[generation] =
                    (speakerRecognitionAudioEnds[generation] ?? 0) &+ duration
            }
        }
        switch source {
        case .microphone:
            microphoneStats.recordAppend()
        case .speaker:
            speakerStats.recordAppend()
        }
        do {
            try appendedAudioDump?.append(buffer, source: source, generation: generation)
        } catch {
            disableSource(
                source,
                kind: "debug-dump-source",
                message: "追加音声ダンプに失敗しました: \(errorDetails(error))"
            )
            return false
        }
        if shouldReportFormat {
            emitStderr("audio-format \(source.rawValue) append=\(formatDescription)")
        }
        return true
    }

    func audioStatsSnapshot(resetVolume: Bool) -> AudioStatsSnapshot {
        sourceLock.lock()
        let snapshot = AudioStatsSnapshot(
            microphone: microphoneStats,
            speaker: speakerStats
        )
        if resetVolume {
            microphoneStats.resetVolumeWindow()
            speakerStats.resetVolumeWindow()
        }
        sourceLock.unlock()
        return snapshot
    }

    private func emitAudioStats() {
        guard !isTerminal() else { return }
        let snapshot = audioStatsSnapshot(resetVolume: true)
        emitStderr(
            "audio-stats \(audioStatsLine(sources: sources, snapshot: snapshot))"
        )
    }

    private func emitNoBufferWarning() {
        guard !isTerminal() else { return }
        let snapshot = audioStatsSnapshot(resetVolume: false)
        let missingSources = missingAudioSources(sources: sources, snapshot: snapshot)
        guard !missingSources.isEmpty else { return }
        let missing = missingSources.map(\.rawValue).joined(separator: ",")
        emitStderr(
            "audio-stats-warning no-buffers-after-10s missing=\(missing) \(audioStatsLine(sources: sources, snapshot: snapshot))"
        )
    }
}

private enum HearingError: LocalizedError {
    case audioTap
    case voiceProcessingDisabled

    var errorDescription: String? {
        switch self {
        case .audioTap: return "マイクの音声タップを設置できません"
        case .voiceProcessingDisabled: return "macOS 標準の音声処理が有効になりませんでした"
        }
    }
}

struct Arguments {
    let locale: Locale
    let engine: SpeechEngine
    let inputDevice: String
    let parentPID: pid_t?
    let excludedProcessPIDs: [pid_t]
    let sources: Set<AudioSource>
    let debugInputWavPath: String?
    let debugDumpAppendedPath: String?
    let debugRequestAuth: Bool
    let debugRequestScreenCaptureAuth: Bool
    let speakerBackend: SpeakerBackend
    let speakerDevices: [String]
    let speakerIdentificationEnabled: Bool
    let speakerModelPath: String?
    let speakerLedgerPath: String?
    let speakerSessionID: String?
}

func parseArguments(_ arguments: [String] = Array(CommandLine.arguments.dropFirst())) -> Arguments {
    guard arguments.count >= 6,
          arguments[0] == "--locale",
          arguments[2] == "--input-device",
          arguments[4] == "--sources" else {
        emit(["event": "error", "kind": "arguments", "message": "--locale、--input-device、--sources を指定してください。任意で --engine auto|analyzer|sf、--debug-input-wav <path>、--debug-dump-appended <dir>、--speaker-identification、--speaker-model <path>、--speaker-ledger <path>、--debug-request-auth、または --debug-request-screen-capture-auth を追加できます"])
        exitAfterEmittedErrors()
    }
    var debugInputWavPath: String?
    var debugDumpAppendedPath: String?
    var debugRequestAuth = false
    var debugRequestScreenCaptureAuth = false
    var speakerIdentificationEnabled = false
    var speakerModelPath: String?
    var speakerLedgerPath: String?
    var speakerSessionID: String?
    var parentPID: pid_t?
    var excludedProcessPIDs: [pid_t] = []
    var backendSelection: String?
    var speakerDevices: [String] = []
    var engineSelection: String?
    var index = 6
    while index < arguments.count {
        switch arguments[index] {
        case "--parent-pid":
            guard parentPID == nil, index + 1 < arguments.count,
                  let value = pid_t(arguments[index + 1]), value > 1 else {
                emit(["event": "error", "kind": "arguments", "message": "--parent-pid は正の PID を一度だけ指定してください"])
                exitAfterEmittedErrors()
            }
            parentPID = value
            index += 2
        case "--exclude-pid":
            guard index + 1 < arguments.count,
                  let value = pid_t(arguments[index + 1]), value > 1 else {
                emit(["event": "error", "kind": "arguments", "message": "--exclude-pid には正の PID が必要です"])
                exitAfterEmittedErrors()
            }
            if !excludedProcessPIDs.contains(value) { excludedProcessPIDs.append(value) }
            index += 2
        case "--engine":
            guard engineSelection == nil, index + 1 < arguments.count else {
                emit(["event": "error", "kind": "arguments", "message": "--engine は値を付けて一度だけ指定してください"])
                exitAfterEmittedErrors()
            }
            engineSelection = arguments[index + 1]
            index += 2
        case "--speaker-backend":
            guard backendSelection == nil, index + 1 < arguments.count else {
                emit(["event": "error", "kind": "arguments", "message": "--speaker-backend は値を付けて一度だけ指定してください"])
                exitAfterEmittedErrors()
            }
            backendSelection = arguments[index + 1]
            index += 2
        case let option where option.hasPrefix("--speaker-device="):
            let uid = String(option.dropFirst("--speaker-device=".count))
            guard !uid.isEmpty,
                  uid.utf8.count <= 512,
                  !uid.unicodeScalars.contains(where: CharacterSet.controlCharacters.contains) else {
                emit(["event": "error", "kind": "arguments", "message": "--speaker-device の UID が無効です"])
                exitAfterEmittedErrors()
            }
            if !speakerDevices.contains(uid) { speakerDevices.append(uid) }
            index += 1
        case "--debug-input-wav":
            guard debugInputWavPath == nil,
                  index + 1 < arguments.count,
                  !arguments[index + 1].isEmpty,
                  !arguments[index + 1].hasPrefix("--") else {
                emit(["event": "error", "kind": "arguments", "message": "デバッグ入力は --debug-input-wav <path> で指定してください"])
                exitAfterEmittedErrors()
            }
            debugInputWavPath = arguments[index + 1]
            index += 2
        case "--debug-dump-appended":
            guard debugDumpAppendedPath == nil,
                  index + 1 < arguments.count,
                  !arguments[index + 1].isEmpty,
                  !arguments[index + 1].hasPrefix("--") else {
                emit(["event": "error", "kind": "arguments", "message": "追加音声ダンプは --debug-dump-appended <dir> で指定してください"])
                exitAfterEmittedErrors()
            }
            debugDumpAppendedPath = arguments[index + 1]
            index += 2
        case "--debug-request-auth":
            guard !debugRequestAuth else {
                emit(["event": "error", "kind": "arguments", "message": "--debug-request-auth は一度だけ指定してください"])
                exitAfterEmittedErrors()
            }
            debugRequestAuth = true
            index += 1
        case "--debug-request-screen-capture-auth":
            guard !debugRequestScreenCaptureAuth else {
                emit(["event": "error", "kind": "arguments", "message": "--debug-request-screen-capture-auth は一度だけ指定してください"])
                exitAfterEmittedErrors()
            }
            debugRequestScreenCaptureAuth = true
            index += 1
        case "--speaker-identification":
            guard !speakerIdentificationEnabled else {
                emit(["event": "error", "kind": "arguments", "message": "--speaker-identification は一度だけ指定してください"])
                exitAfterEmittedErrors()
            }
            speakerIdentificationEnabled = true
            index += 1
        case "--speaker-model":
            guard speakerModelPath == nil,
                  index + 1 < arguments.count,
                  !arguments[index + 1].isEmpty,
                  !arguments[index + 1].hasPrefix("--") else {
                emit(["event": "error", "kind": "arguments", "message": "話者識別モデルは --speaker-model <path> で指定してください"])
                exitAfterEmittedErrors()
            }
            speakerModelPath = arguments[index + 1]
            index += 2
        case "--speaker-ledger":
            guard speakerLedgerPath == nil,
                  index + 1 < arguments.count,
                  !arguments[index + 1].isEmpty,
                  !arguments[index + 1].hasPrefix("--") else {
                emit(["event": "error", "kind": "arguments", "message": "話者台帳は --speaker-ledger <path> で指定してください"])
                exitAfterEmittedErrors()
            }
            speakerLedgerPath = arguments[index + 1]
            index += 2
        case "--speaker-session-id":
            guard speakerSessionID == nil,
                  index + 1 < arguments.count,
                  UUID(uuidString: arguments[index + 1]) != nil else {
                emit(["event": "error", "kind": "arguments", "message": "--speaker-session-id は UUID を一度だけ指定してください"])
                exitAfterEmittedErrors()
            }
            speakerSessionID = arguments[index + 1].lowercased()
            index += 2
        default:
            emit(["event": "error", "kind": "arguments", "message": "未対応の引数です: \(arguments[index])"])
            exitAfterEmittedErrors()
        }
    }
    let sourceValues = arguments[5].split(separator: ",").compactMap { AudioSource(rawValue: String($0)) }
    let sources = Set(sourceValues)
    guard !sources.isEmpty, sources.count == sourceValues.count else {
        emit(["event": "error", "kind": "arguments", "message": "--sources は microphone または speaker で指定してください"])
        exitAfterEmittedErrors()
    }
    guard debugInputWavPath == nil || sources.contains(.microphone) else {
        emit(["event": "error", "kind": "arguments", "message": "--debug-input-wav は microphone source と一緒に指定してください"])
        exitAfterEmittedErrors()
    }
    let locale = arguments[1] == "system" ? Locale.current : Locale(identifier: arguments[1])
    let engine: SpeechEngine
    do {
        engine = try SpeechEngine.resolve(engineSelection ?? "auto")
    } catch let failure as SpeechAnalysisFailure {
        emit(["event": "error", "kind": failure.kind, "message": failure.message])
        exitAfterEmittedErrors()
    } catch {
        emit(["event": "error", "kind": "arguments", "message": "音声認識 engine を選択できませんでした"])
        exitAfterEmittedErrors()
    }
    let speakerBackend: SpeakerBackend
    do {
        speakerBackend = try SpeakerBackend.select(backendSelection ?? "auto")
    } catch {
        emit(["event": "error", "kind": "arguments", "message": error.localizedDescription])
        exitAfterEmittedErrors()
    }
    guard backendSelection == nil || sources.contains(.speaker) else {
        emit(["event": "error", "kind": "arguments", "message": "--speaker-backend は speaker source と一緒に指定してください"])
        exitAfterEmittedErrors()
    }
    guard speakerDevices.isEmpty || sources.contains(.speaker) else {
        emit(["event": "error", "kind": "arguments", "message": "--speaker-device は speaker source と一緒に指定してください"])
        exitAfterEmittedErrors()
    }
    guard speakerDevices.isEmpty || speakerBackend == .processTap else {
        emit(["event": "error", "kind": "speaker-device-unsupported", "message": "出力デバイス指定には macOS 14.2 以降が必要です"])
        exitAfterEmittedErrors()
    }
    guard !speakerIdentificationEnabled || sources.count == 1 else {
        emit(["event": "error", "kind": "arguments", "message": "--speaker-identification には入力源を一つ指定してください"])
        exitAfterEmittedErrors()
    }
    guard speakerModelPath == nil || !sources.isEmpty else {
        emit(["event": "error", "kind": "arguments", "message": "--speaker-model には入力源が必要です"])
        exitAfterEmittedErrors()
    }
    guard speakerLedgerPath == nil || !sources.isEmpty else {
        emit(["event": "error", "kind": "arguments", "message": "--speaker-ledger には入力源が必要です"])
        exitAfterEmittedErrors()
    }
    return Arguments(
        locale: locale,
        engine: engine,
        inputDevice: arguments[3],
        parentPID: parentPID,
        excludedProcessPIDs: excludedProcessPIDs,
        sources: sources,
        debugInputWavPath: debugInputWavPath,
        debugDumpAppendedPath: debugDumpAppendedPath,
        debugRequestAuth: debugRequestAuth,
        debugRequestScreenCaptureAuth: debugRequestScreenCaptureAuth,
        speakerBackend: speakerBackend,
        speakerDevices: speakerDevices,
        speakerIdentificationEnabled: speakerIdentificationEnabled,
        speakerModelPath: speakerModelPath,
        speakerLedgerPath: speakerLedgerPath,
        speakerSessionID: speakerSessionID
    )
}

private enum InputDeviceError: LocalizedError {
    case unavailable
    case audioUnit

    var errorDescription: String? {
        switch self {
        case .unavailable: return "選択したマイクが見つかりません"
        case .audioUnit: return "選択したマイクを音声入力へ設定できません"
        }
    }
}

private func selectInputDevice(_ uniqueID: String, inputNode: AVAudioInputNode) throws -> AudioDeviceID {
    guard AVCaptureDevice(uniqueID: uniqueID) != nil,
          let deviceID = coreAudioDeviceID(uniqueID: uniqueID) else {
        throw InputDeviceError.unavailable
    }
    try setInputDevice(deviceID, inputNode: inputNode)
    return deviceID
}

private func useDefaultInputDevice(inputNode: AVAudioInputNode) throws -> AudioDeviceID {
    guard let deviceID = defaultInputDeviceID() else { throw InputDeviceError.unavailable }
    try setInputDevice(deviceID, inputNode: inputNode)
    return deviceID
}

private func setInputDevice(_ deviceID: AudioDeviceID, inputNode: AVAudioInputNode) throws {
    guard let audioUnit = inputNode.audioUnit else { throw InputDeviceError.audioUnit }
    var selected = deviceID
    let status = AudioUnitSetProperty(
        audioUnit,
        kAudioOutputUnitProperty_CurrentDevice,
        kAudioUnitScope_Global,
        0,
        &selected,
        UInt32(MemoryLayout<AudioDeviceID>.size)
    )
    guard status == noErr else { throw InputDeviceError.audioUnit }
}

func microphoneDeviceDiagnostic(
    deviceID: AudioDeviceID,
    nameForDevice: (AudioDeviceID) -> String?,
    transportForDevice: (AudioDeviceID) -> UInt32?
) -> (name: String, bluetooth: Bool?) {
    let transport = transportForDevice(deviceID)
    let bluetooth = transport.map {
        $0 == kAudioDeviceTransportTypeBluetooth || $0 == kAudioDeviceTransportTypeBluetoothLE
    }
    return (nameForDevice(deviceID) ?? "unavailable", bluetooth)
}

private func microphoneDeviceDiagnostic(deviceID: AudioDeviceID) -> (name: String, bluetooth: Bool?) {
    microphoneDeviceDiagnostic(deviceID: deviceID, nameForDevice: microphoneDeviceName,
                               transportForDevice: microphoneDeviceTransport)
}

private func microphoneDeviceName(_ deviceID: AudioDeviceID) -> String? {
    var nameAddress = AudioObjectPropertyAddress(
        mSelector: kAudioObjectPropertyName,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain
    )
    var unmanagedName: Unmanaged<CFString>?
    var nameSize = UInt32(MemoryLayout<CFString?>.size)
    let nameStatus = AudioObjectGetPropertyData(deviceID, &nameAddress, 0, nil, &nameSize, &unmanagedName)
    return nameStatus == noErr ? unmanagedName?.takeRetainedValue() as String? : nil
}

private func microphoneDeviceTransport(_ deviceID: AudioDeviceID) -> UInt32? {
    var address = AudioObjectPropertyAddress(
        mSelector: kAudioDevicePropertyTransportType,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain
    )
    var transport: UInt32 = 0
    var size = UInt32(MemoryLayout<UInt32>.size)
    let status = AudioObjectGetPropertyData(deviceID, &address, 0, nil, &size, &transport)
    return status == noErr ? transport : nil
}

private func defaultInputDeviceAddress() -> AudioObjectPropertyAddress {
    AudioObjectPropertyAddress(
        mSelector: kAudioHardwarePropertyDefaultInputDevice,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain
    )
}

private func defaultInputDeviceID() -> AudioDeviceID? {
    var address = defaultInputDeviceAddress()
    var deviceID = AudioDeviceID(0)
    var size = UInt32(MemoryLayout<AudioDeviceID>.size)
    guard AudioObjectGetPropertyData(
        AudioObjectID(kAudioObjectSystemObject), &address, 0, nil, &size, &deviceID
    ) == noErr else { return nil }
    return deviceID
}

private func coreAudioDeviceID(uniqueID: String) -> AudioDeviceID? {
    var address = AudioObjectPropertyAddress(
        mSelector: kAudioHardwarePropertyDevices,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain
    )
    var size: UInt32 = 0
    guard AudioObjectGetPropertyDataSize(
        AudioObjectID(kAudioObjectSystemObject), &address, 0, nil, &size
    ) == noErr else { return nil }
    let count = Int(size) / MemoryLayout<AudioDeviceID>.size
    var devices = [AudioDeviceID](repeating: 0, count: count)
    guard AudioObjectGetPropertyData(
        AudioObjectID(kAudioObjectSystemObject), &address, 0, nil, &size, &devices
    ) == noErr else { return nil }
    for device in devices {
        var uidAddress = AudioObjectPropertyAddress(
            mSelector: kAudioDevicePropertyDeviceUID,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain
        )
        var uid: Unmanaged<CFString>?
        var uidSize = UInt32(MemoryLayout<Unmanaged<CFString>?>.size)
        if AudioObjectGetPropertyData(device, &uidAddress, 0, nil, &uidSize, &uid) == noErr,
           uid?.takeUnretainedValue() as String? == uniqueID {
            return device
        }
    }
    return nil
}
