import AVFoundation
import CoreMedia
import Darwin
import Foundation
import ScreenCaptureKit

@MainActor
public final class RealtimeAudioRecorder: NSObject, ObservableObject {
    public enum CaptureMode: String, CaseIterable, Identifiable, Sendable {
        case micOnly = "仅麦克风"
        case micAndSystem = "麦克风 + 系统音频（双声道）"

        public var id: String { rawValue }
        public var channelCount: Int { self == .micAndSystem ? 2 : 1 }
    }

    @Published public var mode: CaptureMode = .micOnly
    @Published public private(set) var isRecording: Bool = false
    @Published public private(set) var isTransitioning: Bool = false
    @Published public private(set) var elapsedSec: Int = 0
    @Published public private(set) var micLevel: Float = 0
    @Published public private(set) var systemLevel: Float = 0
    @Published public var lastError: String?

    private let outputDirURL: URL
    private let cleanupBox = NonIsolatedCleanupBox()
    private var audioEngine: AVAudioEngine?
    private var configChangeObserver: NSObjectProtocol?
    private var scStream: SCStream?
    private var scOutputBridge: SystemAudioStreamBridge?
    private var writer: AudioPCMWriter?
    private var elapsedTimer: Timer?
    private var startedAt: Date?
    private var captureGeneration: UInt64 = 0
    private let streamSampleQueue = DispatchQueue(label: "com.localaiworkbench.audio.screen", qos: .userInitiated)
    private let levelThrottle = LevelThrottle()

    private static let filenameFormatterLock = NSLock()
    private static let filenameDateFormatter: DateFormatter = {
        let fmt = DateFormatter()
        fmt.locale = Locale(identifier: "en_US_POSIX")
        fmt.dateFormat = "yyyyMMdd-HHmmss-SSS"
        return fmt
    }()

    public init(outputDirURL: URL) {
        self.outputDirURL = outputDirURL
        super.init()
    }

    deinit {
        cleanupBox.cleanup()
    }

    public func start() async -> Bool {
        guard !isRecording, !isTransitioning else { return false }
        isTransitioning = true
        defer { isTransitioning = false }
        captureGeneration &+= 1
        let gen = captureGeneration
        lastError = nil
        micLevel = 0
        systemLevel = 0
        elapsedSec = 0

        let micAllowed = await requestMicrophonePermission()
        guard gen == captureGeneration else { return false }
        guard micAllowed else {
            lastError = "未获得麦克风权限。请在「系统设置 → 隐私与安全性 → 麦克风」中允许 AI助理。"
            return false
        }

        do {
            try FileManager.default.createDirectory(
                at: outputDirURL,
                withIntermediateDirectories: true,
                attributes: [.posixPermissions: 0o700]
            )
        } catch {
            lastError = "创建语音收件箱目录失败：\(error.localizedDescription)"
            return false
        }

        let currentMode = mode
        let tempURL = outputDirURL.appendingPathComponent(".recording-\(UUID().uuidString).tmp", isDirectory: false)
        let pcmWriter: AudioPCMWriter
        do {
            pcmWriter = try AudioPCMWriter(
                tempURL: tempURL,
                sampleRate: 16_000,
                channels: currentMode.channelCount
            )
        } catch {
            lastError = "创建临时录音文件失败：\(error.localizedDescription)"
            return false
        }
        self.writer = pcmWriter

        // Start microphone capture via AVAudioEngine with stateful AVAudioConverter
        let engine = AVAudioEngine()
        guard installMicTap(on: engine, writer: pcmWriter) else {
            pcmWriter.abortAndRemoveTemp()
            self.writer = nil
            lastError = "未检测到可用麦克风输入设备。"
            return false
        }

        do {
            try engine.start()
        } catch {
            engine.inputNode.removeTap(onBus: 0)
            pcmWriter.abortAndRemoveTemp()
            self.writer = nil
            lastError = "启动麦克风采集失败：\(error.localizedDescription)"
            return false
        }
        self.audioEngine = engine
        cleanupBox.set(engine: engine, timer: nil, observer: nil, stream: nil, bridge: nil)

        let observer = NotificationCenter.default.addObserver(
            forName: .AVAudioEngineConfigurationChange,
            object: engine,
            queue: .main
        ) { [weak self] _ in
            Task { @MainActor [weak self] in
                self?.handleMicConfigurationChange()
            }
        }
        self.configChangeObserver = observer
        cleanupBox.set(engine: engine, timer: nil, observer: observer, stream: nil, bridge: nil)

        // Start system audio capture via ScreenCaptureKit when dual-channel mode is enabled
        if currentMode == .micAndSystem {
            do {
                let content = try await SCShareableContent.excludingDesktopWindows(false, onScreenWindowsOnly: false)
                guard gen == captureGeneration else {
                    teardownCaptureHardware()
                    pcmWriter.abortAndRemoveTemp()
                    self.writer = nil
                    return false
                }
                guard let display = content.displays.first else {
                    throw NSError(
                        domain: "RealtimeAudioRecorder",
                        code: 1,
                        userInfo: [NSLocalizedDescriptionKey: "未找到可用显示器以绑定系统音频流"]
                    )
                }
                let filter = SCContentFilter(display: display, excludingWindows: [])
                let cfg = SCStreamConfiguration()
                cfg.capturesAudio = true
                cfg.excludesCurrentProcessAudio = true
                cfg.sampleRate = 16_000
                cfg.channelCount = 2
                // SCStream requires minimal valid video dimensions even for audio-only capture.
                cfg.width = 2
                cfg.height = 2
                cfg.minimumFrameInterval = CMTime(value: 1, timescale: 1)

                let weakSelf = WeakRecorderBox(self)
                let throttle = self.levelThrottle
                let stream = SCStream(filter: filter, configuration: cfg, delegate: nil)
                let bridge = SystemAudioStreamBridge(writer: pcmWriter) { rms in
                    if throttle.shouldUpdateSystem() {
                        Task { @MainActor in
                            weakSelf.recorder?.systemLevel = rms
                        }
                    }
                }
                try stream.addStreamOutput(bridge, type: .audio, sampleHandlerQueue: streamSampleQueue)
                try await stream.startCapture()
                guard gen == captureGeneration else {
                    try? stream.removeStreamOutput(bridge, type: .audio)
                    try? await stream.stopCapture()
                    teardownCaptureHardware()
                    pcmWriter.abortAndRemoveTemp()
                    self.writer = nil
                    return false
                }
                self.scStream = stream
                self.scOutputBridge = bridge
            } catch {
                teardownCaptureHardware()
                pcmWriter.abortAndRemoveTemp()
                self.writer = nil
                lastError = "请在「系统设置 → 隐私与安全性 → 录屏与系统录音」中允许 AI助理（\(error.localizedDescription)）"
                return false
            }
        }

        self.startedAt = Date()
        self.isRecording = true
        self.elapsedTimer?.invalidate()
        let timer = Timer.scheduledTimer(withTimeInterval: 1.0, repeats: true) { [weak self] _ in
            Task { @MainActor in
                guard let self, let started = self.startedAt else { return }
                self.elapsedSec = max(0, Int(Date().timeIntervalSince(started)))
            }
        }
        self.elapsedTimer = timer
        cleanupBox.set(
            engine: self.audioEngine,
            timer: timer,
            observer: self.configChangeObserver,
            stream: self.scStream,
            bridge: self.scOutputBridge
        )
        return true
    }

    public func stopAndFinalize() async -> URL? {
        guard isRecording, !isTransitioning else { return nil }
        isTransitioning = true
        defer { isTransitioning = false }
        captureGeneration &+= 1
        isRecording = false
        elapsedTimer?.invalidate()
        elapsedTimer = nil
        startedAt = nil

        let stream = scStream
        let bridge = scOutputBridge
        let pcmWriter = writer
        scStream = nil
        scOutputBridge = nil
        writer = nil
        cleanupBox.set(engine: audioEngine, timer: nil, observer: configChangeObserver, stream: nil, bridge: nil)

        if let stream {
            if let bridge {
                try? stream.removeStreamOutput(bridge, type: .audio)
            }
            try? await stream.stopCapture()
        }

        teardownMicEngine()

        micLevel = 0
        systemLevel = 0

        guard let pcmWriter else { return nil }

        let finalURL = Self.uniqueRecordingURL(in: outputDirURL, date: Date())
        do {
            try await Task.detached(priority: .userInitiated) {
                try pcmWriter.finalizeAndMove(to: finalURL)
            }.value
            return finalURL
        } catch {
            pcmWriter.abortAndRemoveTemp()
            lastError = "保存录音文件失败：\(error.localizedDescription)"
            return nil
        }
    }

    public func cancel() async {
        captureGeneration &+= 1
        elapsedTimer?.invalidate()
        elapsedTimer = nil
        startedAt = nil
        isRecording = false
        micLevel = 0
        systemLevel = 0

        let stream = scStream
        let bridge = scOutputBridge
        let pcmWriter = writer
        scStream = nil
        scOutputBridge = nil
        writer = nil
        cleanupBox.set(engine: audioEngine, timer: nil, observer: configChangeObserver, stream: nil, bridge: nil)

        if let stream {
            if let bridge {
                try? stream.removeStreamOutput(bridge, type: .audio)
            }
            try? await stream.stopCapture()
        }

        teardownMicEngine()

        if let pcmWriter {
            pcmWriter.abortAndRemoveTemp()
        }
    }

    private func installMicTap(on engine: AVAudioEngine, writer pcmWriter: AudioPCMWriter) -> Bool {
        let inputNode = engine.inputNode
        let inputFormat = inputNode.outputFormat(forBus: 0)
        guard inputFormat.sampleRate > 0, inputFormat.channelCount > 0,
              let targetFormat = AVAudioFormat(
                  commonFormat: .pcmFormatFloat32,
                  sampleRate: 16_000,
                  channels: 1,
                  interleaved: false
              ),
              let converter = AVAudioConverter(from: inputFormat, to: targetFormat) else {
            return false
        }

        let weakSelf = WeakRecorderBox(self)
        let throttle = self.levelThrottle
        var reusableOutBuffer: AVAudioPCMBuffer?
        inputNode.removeTap(onBus: 0)
        inputNode.installTap(onBus: 0, bufferSize: 1024, format: inputFormat) { buffer, _ in
            let ratio = 16_000.0 / max(1.0, inputFormat.sampleRate)
            let outCap = AVAudioFrameCount(max(64, Int(ceil(Double(buffer.frameLength) * ratio)) + 32))
            let outBuffer: AVAudioPCMBuffer
            if let existing = reusableOutBuffer, existing.frameCapacity >= outCap {
                existing.frameLength = 0
                outBuffer = existing
            } else if let created = AVAudioPCMBuffer(pcmFormat: targetFormat, frameCapacity: outCap) {
                reusableOutBuffer = created
                outBuffer = created
            } else {
                return
            }

            var consumed = false
            var convErr: NSError?
            let status = converter.convert(to: outBuffer, error: &convErr) { _, outStatus in
                if consumed {
                    outStatus.pointee = .noDataNow
                    return nil
                }
                consumed = true
                outStatus.pointee = .haveData
                return buffer
            }
            guard status != .error, convErr == nil,
                  outBuffer.frameLength > 0,
                  let chData = outBuffer.floatChannelData?[0] else {
                return
            }
            let count = Int(outBuffer.frameLength)
            let samples = Array(UnsafeBufferPointer(start: chData, count: count))
            let rms = Self.computeNormalizedRMS(samples)
            pcmWriter.appendMicSamples(samples)
            if throttle.shouldUpdateMic() {
                Task { @MainActor in
                    weakSelf.recorder?.micLevel = rms
                }
            }
        }
        return true
    }

    private func handleMicConfigurationChange() {
        guard isRecording, let engine = audioEngine, let pcmWriter = writer else { return }
        engine.stop()
        engine.inputNode.removeTap(onBus: 0)
        guard installMicTap(on: engine, writer: pcmWriter) else {
            lastError = "音频输入设备变更后无法重新绑定麦克风。"
            return
        }
        do {
            try engine.start()
        } catch {
            lastError = "音频输入设备变更后重启麦克风失败：\(error.localizedDescription)"
        }
    }

    private func teardownMicEngine() {
        if let observer = configChangeObserver {
            NotificationCenter.default.removeObserver(observer)
            configChangeObserver = nil
        }
        audioEngine?.inputNode.removeTap(onBus: 0)
        audioEngine?.stop()
        audioEngine = nil
        cleanupBox.set(engine: nil, timer: elapsedTimer, observer: nil, stream: scStream, bridge: scOutputBridge)
    }

    private func teardownCaptureHardware() {
        elapsedTimer?.invalidate()
        elapsedTimer = nil
        startedAt = nil
        let stream = scStream
        let bridge = scOutputBridge
        scStream = nil
        scOutputBridge = nil
        teardownMicEngine()
        if let stream {
            if let bridge {
                try? stream.removeStreamOutput(bridge, type: .audio)
            }
            Task { try? await stream.stopCapture() }
        }
    }

    private func requestMicrophonePermission() async -> Bool {
        switch AVCaptureDevice.authorizationStatus(for: .audio) {
        case .authorized:
            return true
        case .notDetermined:
            return await AVCaptureDevice.requestAccess(for: .audio)
        default:
            return false
        }
    }

    public static func makeRecordingFilename(date: Date, suffix: Int = 0) -> String {
        filenameFormatterLock.lock()
        let stamp = filenameDateFormatter.string(from: date)
        filenameFormatterLock.unlock()
        let base = "recording-\(stamp)"
        return suffix == 0 ? "\(base).wav" : "\(base)-\(suffix).wav"
    }

    private static func uniqueRecordingURL(in dirURL: URL, date: Date) -> URL {
        let fm = FileManager.default
        var suffix = 0
        while suffix < 10_000 {
            let candidate = dirURL.appendingPathComponent(makeRecordingFilename(date: date, suffix: suffix), isDirectory: false)
            if !fm.fileExists(atPath: candidate.path) {
                return candidate
            }
            suffix += 1
        }
        return dirURL.appendingPathComponent("recording-\(UUID().uuidString).wav", isDirectory: false)
    }

    nonisolated fileprivate static func computeNormalizedRMS(_ samples: [Float]) -> Float {
        guard !samples.isEmpty else { return 0 }
        var sumSq: Float = 0
        for s in samples {
            sumSq += s * s
        }
        let rms = sqrt(sumSq / Float(samples.count))
        // Scale typical speech RMS (~0.01–0.2) comfortably onto 0...1 meter range.
        return min(1.0, max(0.0, rms * 4.5))
    }
}

private final class NonIsolatedCleanupBox: @unchecked Sendable {
    private let lock = NSLock()
    private var engine: AVAudioEngine?
    private var timer: Timer?
    private var observer: NSObjectProtocol?
    private var stream: SCStream?
    private var bridge: SystemAudioStreamBridge?

    func set(
        engine: AVAudioEngine?,
        timer: Timer?,
        observer: NSObjectProtocol?,
        stream: SCStream?,
        bridge: SystemAudioStreamBridge?
    ) {
        lock.lock()
        self.engine = engine
        self.timer = timer
        self.observer = observer
        self.stream = stream
        self.bridge = bridge
        lock.unlock()
    }

    func cleanup() {
        lock.lock()
        let eng = engine
        let tmr = timer
        let obs = observer
        let strm = stream
        let brg = bridge
        engine = nil
        timer = nil
        observer = nil
        stream = nil
        bridge = nil
        lock.unlock()

        if let tmr {
            if Thread.isMainThread {
                tmr.invalidate()
            } else {
                DispatchQueue.main.async { tmr.invalidate() }
            }
        }
        if let obs {
            NotificationCenter.default.removeObserver(obs)
        }
        eng?.inputNode.removeTap(onBus: 0)
        eng?.stop()
        if let strm {
            if let brg {
                try? strm.removeStreamOutput(brg, type: .audio)
            }
            Task { try? await strm.stopCapture() }
        }
    }
}

private final class WeakRecorderBox: @unchecked Sendable {
    weak var recorder: RealtimeAudioRecorder?
    init(_ recorder: RealtimeAudioRecorder) { self.recorder = recorder }
}

private final class LevelThrottle: @unchecked Sendable {
    private let lock = NSLock()
    private var lastMicAt: CFAbsoluteTime = 0
    private var lastSysAt: CFAbsoluteTime = 0

    func shouldUpdateMic() -> Bool {
        lock.lock(); defer { lock.unlock() }
        let now = CFAbsoluteTimeGetCurrent()
        if now - lastMicAt >= 0.08 {
            lastMicAt = now
            return true
        }
        return false
    }

    func shouldUpdateSystem() -> Bool {
        lock.lock(); defer { lock.unlock() }
        let now = CFAbsoluteTimeGetCurrent()
        if now - lastSysAt >= 0.08 {
            lastSysAt = now
            return true
        }
        return false
    }
}

private final class SystemAudioStreamBridge: NSObject, SCStreamOutput, SCStreamDelegate, @unchecked Sendable {
    private let writer: AudioPCMWriter
    private let onLevel: (Float) -> Void
    private let targetFormat: AVAudioFormat?
    private var converter: AVAudioConverter?
    private var converterSignature: String = ""

    init(writer: AudioPCMWriter, onLevel: @escaping (Float) -> Void) {
        self.writer = writer
        self.onLevel = onLevel
        self.targetFormat = AVAudioFormat(
            commonFormat: .pcmFormatFloat32,
            sampleRate: 16_000,
            channels: 1,
            interleaved: false
        )
    }

    func stream(
        _ stream: SCStream,
        didOutputSampleBuffer sampleBuffer: CMSampleBuffer,
        of outputType: SCStreamOutputType
    ) {
        guard outputType == .audio,
              CMSampleBufferDataIsReady(sampleBuffer),
              let fmtDesc = CMSampleBufferGetFormatDescription(sampleBuffer),
              let asbdPtr = CMAudioFormatDescriptionGetStreamBasicDescription(fmtDesc),
              let targetFormat else {
            return
        }
        let frameCount = CMSampleBufferGetNumSamples(sampleBuffer)
        let asbd = asbdPtr.pointee
        guard frameCount > 0, asbd.mSampleRate > 0, asbd.mChannelsPerFrame > 0 else { return }

        let sig = "\(asbd.mSampleRate)-\(asbd.mFormatID)-\(asbd.mFormatFlags)-\(asbd.mBitsPerChannel)-\(asbd.mChannelsPerFrame)-\(asbd.mBytesPerFrame)"
        guard let sourceFormat = AVAudioFormat(streamDescription: asbdPtr) else { return }
        if converter == nil || converterSignature != sig {
            converter = AVAudioConverter(from: sourceFormat, to: targetFormat)
            converterSignature = sig
        }
        guard let converter else { return }

        // Handle arbitrary contiguous or non-contiguous AudioBufferLists safely.
        var ablSize = 0
        let sizeStatus = CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
            sampleBuffer,
            bufferListSizeNeededOut: &ablSize,
            bufferListOut: nil,
            bufferListSize: 0,
            blockBufferAllocator: nil,
            blockBufferMemoryAllocator: nil,
            flags: 0,
            blockBufferOut: nil
        )
        guard (sizeStatus == noErr || sizeStatus == kCMSampleBufferError_BufferHasNoSampleSizes),
              ablSize >= MemoryLayout<AudioBufferList>.size else {
            return
        }

        let rawABL = UnsafeMutableRawPointer.allocate(
            byteCount: ablSize,
            alignment: MemoryLayout<AudioBufferList>.alignment
        )
        defer { rawABL.deallocate() }
        let ablPtr = rawABL.bindMemory(to: AudioBufferList.self, capacity: 1)

        var retainedBlockBuffer: CMBlockBuffer?
        let fillStatus = CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
            sampleBuffer,
            bufferListSizeNeededOut: nil,
            bufferListOut: ablPtr,
            bufferListSize: ablSize,
            blockBufferAllocator: nil,
            blockBufferMemoryAllocator: nil,
            flags: kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment,
            blockBufferOut: &retainedBlockBuffer
        )
        guard fillStatus == noErr else { return }
        let _ = retainedBlockBuffer // Keep backing storage alive until memcpy finishes.

        let srcBuffers = UnsafeMutableAudioBufferListPointer(ablPtr)
        let bytesPerFrame = Int(asbd.mBytesPerFrame)
        guard bytesPerFrame > 0, !srcBuffers.isEmpty else { return }

        var actualFrames = frameCount
        for buf in srcBuffers {
            let capFrames = Int(buf.mDataByteSize) / bytesPerFrame
            actualFrames = min(actualFrames, capFrames)
        }
        guard actualFrames > 0,
              let inputBuffer = AVAudioPCMBuffer(
                  pcmFormat: sourceFormat,
                  frameCapacity: AVAudioFrameCount(actualFrames)
              ) else {
            return
        }
        inputBuffer.frameLength = AVAudioFrameCount(actualFrames)

        let dstBuffers = UnsafeMutableAudioBufferListPointer(inputBuffer.mutableAudioBufferList)
        let copyCount = min(srcBuffers.count, dstBuffers.count)
        let copyBytes = actualFrames * bytesPerFrame
        for i in 0..<copyCount {
            guard let src = srcBuffers[i].mData, let dst = dstBuffers[i].mData else { return }
            let n = min(copyBytes, min(Int(srcBuffers[i].mDataByteSize), Int(dstBuffers[i].mDataByteSize)))
            guard n > 0 else { return }
            memcpy(dst, src, n)
            dstBuffers[i].mDataByteSize = UInt32(n)
        }

        let ratio = 16_000.0 / max(1.0, asbd.mSampleRate)
        let outCap = AVAudioFrameCount(max(64, Int(ceil(Double(actualFrames) * ratio)) + 32))
        guard let outBuffer = AVAudioPCMBuffer(pcmFormat: targetFormat, frameCapacity: outCap) else { return }

        var consumed = false
        var convErr: NSError?
        let convStatus = converter.convert(to: outBuffer, error: &convErr) { _, outStatus in
            if consumed {
                outStatus.pointee = .noDataNow
                return nil
            }
            consumed = true
            outStatus.pointee = .haveData
            return inputBuffer
        }
        guard convStatus != .error, convErr == nil,
              outBuffer.frameLength > 0,
              let chData = outBuffer.floatChannelData?[0] else {
            return
        }
        let samples = Array(UnsafeBufferPointer(start: chData, count: Int(outBuffer.frameLength)))
        let rms = RealtimeAudioRecorder.computeNormalizedRMS(samples)
        writer.appendSystemSamples(samples)
        onLevel(rms)
    }
}

private final class AudioPCMWriter: @unchecked Sendable {
    private let tempURL: URL
    private let sampleRate: UInt32
    private let channels: UInt16
    private let queue = DispatchQueue(label: "com.localaiworkbench.audio.writer", qos: .userInitiated)
    private var fd: Int32 = -1
    private var dataBytesWritten: UInt64 = 0
    private var micBuffer: [Float] = []
    private var sysBuffer: [Float] = []
    private var finalized = false
    private var writeFailed = false
    private var writeErrorCode: Int32 = 0

    init(tempURL: URL, sampleRate: UInt32, channels: Int) throws {
        self.tempURL = tempURL
        self.sampleRate = sampleRate
        self.channels = UInt16(max(1, min(2, channels)))

        let opened = Darwin.open(tempURL.path, O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW, 0o600)
        guard opened >= 0 else {
            throw NSError(
                domain: NSPOSIXErrorDomain,
                code: Int(errno),
                userInfo: [NSLocalizedDescriptionKey: "open(\(tempURL.lastPathComponent)) failed: errno \(errno)"]
            )
        }
        self.fd = opened
        let header = Self.buildWavHeader(sampleRate: sampleRate, channels: self.channels, dataBytes: 0)
        if !writeAllChecked(fd: opened, bytes: header) {
            let err = writeErrorCode
            Darwin.close(opened)
            self.fd = -1
            try? FileManager.default.removeItem(at: tempURL)
            throw NSError(
                domain: NSPOSIXErrorDomain,
                code: Int(err),
                userInfo: [NSLocalizedDescriptionKey: "写入录音文件头失败 (errno \(err))"]
            )
        }
    }

    deinit {
        if fd >= 0 {
            Darwin.close(fd)
            fd = -1
        }
    }

    private static let maxPendingSamplesPerChannel = 16_000 * 15 // 15s safety cap if disk stalls
    private var pcmScratch: [Int16] = []

    func appendMicSamples(_ samples: [Float]) {
        guard !samples.isEmpty else { return }
        queue.async { [weak self] in
            guard let self, self.fd >= 0, !self.finalized, !self.writeFailed else { return }
            if self.channels == 1 {
                self.writeMono(samples)
            } else {
                self.micBuffer.append(contentsOf: samples)
                if self.micBuffer.count > Self.maxPendingSamplesPerChannel {
                    self.micBuffer.removeFirst(self.micBuffer.count - Self.maxPendingSamplesPerChannel)
                }
                self.drainStereo(flushAll: false)
            }
        }
    }

    func appendSystemSamples(_ samples: [Float]) {
        guard !samples.isEmpty, channels == 2 else { return }
        queue.async { [weak self] in
            guard let self, self.fd >= 0, !self.finalized, !self.writeFailed else { return }
            self.sysBuffer.append(contentsOf: samples)
            if self.sysBuffer.count > Self.maxPendingSamplesPerChannel {
                self.sysBuffer.removeFirst(self.sysBuffer.count - Self.maxPendingSamplesPerChannel)
            }
            self.drainStereo(flushAll: false)
        }
    }

    func finalizeAndMove(to destinationURL: URL) throws {
        var failure: Error?
        queue.sync {
            guard fd >= 0, !finalized else {
                failure = NSError(
                    domain: "RealtimeAudioRecorder",
                    code: 2,
                    userInfo: [NSLocalizedDescriptionKey: "录音写入句柄已关闭"]
                )
                return
            }
            if channels == 2 && !writeFailed {
                drainStereo(flushAll: true)
            }
            finalized = true

            if !writeFailed {
                let safeDataBytes = UInt32(min(dataBytesWritten, UInt64(UInt32.max - 36)))
                let header = Self.buildWavHeader(sampleRate: sampleRate, channels: channels, dataBytes: safeDataBytes)
                if Darwin.lseek(fd, 0, SEEK_SET) < 0 {
                    recordWriteFailure(errno)
                } else if !writeAllChecked(fd: fd, bytes: header) {
                    // writeFailed already recorded
                } else if Darwin.fsync(fd) != 0 {
                    recordWriteFailure(errno)
                }
            }

            Darwin.close(fd)
            fd = -1

            if writeFailed {
                failure = NSError(
                    domain: NSPOSIXErrorDomain,
                    code: Int(writeErrorCode),
                    userInfo: [NSLocalizedDescriptionKey: "写入或同步录音文件失败 (errno \(writeErrorCode))"]
                )
            }
        }

        if let failure {
            try? FileManager.default.removeItem(at: tempURL)
            throw failure
        }

        do {
            try FileManager.default.moveItem(at: tempURL, to: destinationURL)
            _ = Darwin.chmod(destinationURL.path, 0o600)
        } catch {
            try? FileManager.default.removeItem(at: tempURL)
            throw error
        }
    }

    func abortAndRemoveTemp() {
        queue.sync {
            finalized = true
            micBuffer.removeAll(keepingCapacity: false)
            sysBuffer.removeAll(keepingCapacity: false)
            if fd >= 0 {
                Darwin.close(fd)
                fd = -1
            }
        }
        try? FileManager.default.removeItem(at: tempURL)
    }

    private func recordWriteFailure(_ code: Int32) {
        if !writeFailed {
            writeFailed = true
            writeErrorCode = code == 0 ? EIO : code
        }
    }

    private func writeMono(_ samples: [Float]) {
        if pcmScratch.count < samples.count {
            pcmScratch = [Int16](repeating: 0, count: samples.count)
        }
        for i in 0..<samples.count {
            pcmScratch[i] = Self.floatToInt16(samples[i])
        }
        pcmScratch.prefix(samples.count).withUnsafeBytes { raw in
            guard let ptr = raw.baseAddress else { return }
            if writeRawChecked(fd: fd, ptr: ptr, count: raw.count) {
                dataBytesWritten += UInt64(raw.count)
            }
        }
    }

    private func drainStereo(flushAll: Bool) {
        let paired = min(micBuffer.count, sysBuffer.count)
        if paired > 0 {
            writeStereoFrames(count: paired)
        }
        guard !writeFailed else { return }
        // Prevent silence/paused stream from stalling the other channel (cap drift at 200ms = 3200 frames).
        let maxLag = 3200
        if flushAll {
            let remaining = max(micBuffer.count, sysBuffer.count)
            if remaining > 0 {
                writeStereoFrames(count: remaining)
            }
        } else if micBuffer.count > maxLag || sysBuffer.count > maxLag {
            let overflow = max(micBuffer.count, sysBuffer.count) - 800
            if overflow > 0 {
                writeStereoFrames(count: overflow)
            }
        }
    }

    private func writeStereoFrames(count: Int) {
        let needed = count * 2
        if pcmScratch.count < needed {
            pcmScratch = [Int16](repeating: 0, count: needed)
        }
        for i in 0..<count {
            let l: Float = i < micBuffer.count ? micBuffer[i] : 0
            let r: Float = i < sysBuffer.count ? sysBuffer[i] : 0
            pcmScratch[i * 2] = Self.floatToInt16(l)
            pcmScratch[i * 2 + 1] = Self.floatToInt16(r)
        }
        let dropMic = min(count, micBuffer.count)
        let dropSys = min(count, sysBuffer.count)
        if dropMic > 0 { micBuffer.removeFirst(dropMic) }
        if dropSys > 0 { sysBuffer.removeFirst(dropSys) }

        pcmScratch.prefix(needed).withUnsafeBytes { raw in
            guard let ptr = raw.baseAddress else { return }
            if writeRawChecked(fd: fd, ptr: ptr, count: raw.count) {
                dataBytesWritten += UInt64(raw.count)
            }
        }
    }

    private static func floatToInt16(_ s: Float) -> Int16 {
        let clamped = max(-1.0, min(1.0, s))
        return Int16((clamped * 32767.0).rounded())
    }

    private static func buildWavHeader(sampleRate: UInt32, channels: UInt16, dataBytes: UInt32) -> [UInt8] {
        let byteRate = sampleRate * UInt32(channels) * 2
        let blockAlign = channels * 2
        let riffSize = dataBytes &+ 36
        var h: [UInt8] = []
        h.reserveCapacity(44)
        h.append(contentsOf: [0x52, 0x49, 0x46, 0x46]) // "RIFF"
        h.append(contentsOf: withUnsafeBytes(of: riffSize.littleEndian) { Array($0) })
        h.append(contentsOf: [0x57, 0x41, 0x56, 0x45]) // "WAVE"
        h.append(contentsOf: [0x66, 0x6D, 0x74, 0x20]) // "fmt "
        h.append(contentsOf: withUnsafeBytes(of: UInt32(16).littleEndian) { Array($0) })
        h.append(contentsOf: withUnsafeBytes(of: UInt16(1).littleEndian) { Array($0) }) // PCM
        h.append(contentsOf: withUnsafeBytes(of: channels.littleEndian) { Array($0) })
        h.append(contentsOf: withUnsafeBytes(of: sampleRate.littleEndian) { Array($0) })
        h.append(contentsOf: withUnsafeBytes(of: byteRate.littleEndian) { Array($0) })
        h.append(contentsOf: withUnsafeBytes(of: blockAlign.littleEndian) { Array($0) })
        h.append(contentsOf: withUnsafeBytes(of: UInt16(16).littleEndian) { Array($0) })
        h.append(contentsOf: [0x64, 0x61, 0x74, 0x61]) // "data"
        h.append(contentsOf: withUnsafeBytes(of: dataBytes.littleEndian) { Array($0) })
        return h
    }

    private func writeAllChecked(fd: Int32, bytes: [UInt8]) -> Bool {
        bytes.withUnsafeBytes { raw in
            guard let ptr = raw.baseAddress else { return true }
            return writeRawChecked(fd: fd, ptr: ptr, count: raw.count)
        }
    }

    private func writeRawChecked(fd: Int32, ptr: UnsafeRawPointer, count: Int) -> Bool {
        var sent = 0
        while sent < count {
            let n = Darwin.write(fd, ptr.advanced(by: sent), count - sent)
            if n < 0 {
                if errno == EINTR { continue }
                recordWriteFailure(errno)
                return false
            }
            if n == 0 {
                recordWriteFailure(EIO)
                return false
            }
            sent += n
        }
        return true
    }
}
