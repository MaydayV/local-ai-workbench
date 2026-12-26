import CoreGraphics
import Foundation
import ImageIO
import PDFKit
import Vision

public enum VisionOCRError: Error, LocalizedError, Sendable {
    case unreadableFile(String)
    case invalidImage(String)
    case invalidPDF(String)

    public var errorDescription: String? {
        switch self {
        case .unreadableFile(let path): return "Unreadable file: \(path)"
        case .invalidImage(let path): return "Unable to decode image: \(path)"
        case .invalidPDF(let path): return "Unable to open PDF: \(path)"
        }
    }
}

public enum VisionOCR {
    public static let lockedLanguages: [String] = ["zh-Hans", "en-US"]
    public static let lockedUsesLanguageCorrection: Bool = true
    public static let maxLongEdgePixels: Int = 2400
    public static let maxPDFPages: Int = 20
    public static let minimumDPI: Int = 200

    public static func recognize(files: [String], dpi: Int = 200) -> VisionOCRResponse {
        let effectiveDPI = max(dpi, minimumDPI)

        // Reuse a single configured VNRecognizeTextRequest across the entire batch.
        let request = VNRecognizeTextRequest()
        request.recognitionLevel = .accurate
        request.recognitionLanguages = lockedLanguages
        request.usesLanguageCorrection = lockedUsesLanguageCorrection

        var fileResults: [VisionOCRFileResult] = []
        fileResults.reserveCapacity(files.count)

        for rawPath in files {
            do {
                let expandedPath = (rawPath as NSString).expandingTildeInPath
                let url = URL(fileURLWithPath: expandedPath)
                guard FileManager.default.isReadableFile(atPath: expandedPath) else {
                    throw VisionOCRError.unreadableFile(rawPath)
                }

                if url.pathExtension.lowercased() == "pdf" {
                    let pages = try recognizePDF(url: url, dpi: effectiveDPI, request: request)
                    fileResults.append(VisionOCRFileResult(file: rawPath, ok: true, error: nil, pages: pages))
                } else {
                    let pageResult = try autoreleasepool { () throws -> VisionOCRPageResult in
                        let cgImage = try loadDownscaledImage(url: url, maxLongEdge: maxLongEdgePixels)
                        let (text, confidence) = try performOCR(on: cgImage, request: request)
                        return VisionOCRPageResult(page: 1, text: text, confidence: confidence)
                    }
                    fileResults.append(
                        VisionOCRFileResult(
                            file: rawPath,
                            ok: true,
                            error: nil,
                            pages: [pageResult]
                        )
                    )
                }
            } catch {
                fileResults.append(
                    VisionOCRFileResult(
                        file: rawPath,
                        ok: false,
                        error: error.localizedDescription,
                        pages: []
                    )
                )
            }
        }

        let anySucceeded = fileResults.contains { $0.ok }
        return VisionOCRResponse(
            ok: anySucceeded,
            languages: lockedLanguages,
            usesLanguageCorrection: lockedUsesLanguageCorrection,
            results: fileResults
        )
    }

    /// Exposed for unit testing pre-Vision downscaling invariants.
    public static func loadDownscaledImage(url: URL, maxLongEdge: Int = maxLongEdgePixels) throws -> CGImage {
        guard let source = CGImageSourceCreateWithURL(url as CFURL, nil) else {
            throw VisionOCRError.invalidImage(url.path)
        }

        let props = CGImageSourceCopyPropertiesAtIndex(source, 0, nil) as? [CFString: Any]
        let pixelWidth = (props?[kCGImagePropertyPixelWidth] as? NSNumber)?.intValue ?? 0
        let pixelHeight = (props?[kCGImagePropertyPixelHeight] as? NSNumber)?.intValue ?? 0
        let currentMax = max(pixelWidth, pixelHeight)

        let targetMax = (currentMax > 0 && currentMax <= maxLongEdge) ? currentMax : maxLongEdge
        let options: [CFString: Any] = [
            kCGImageSourceCreateThumbnailFromImageAlways: true,
            kCGImageSourceCreateThumbnailWithTransform: true,
            kCGImageSourceThumbnailMaxPixelSize: targetMax
        ]
        if let thumb = CGImageSourceCreateThumbnailAtIndex(source, 0, options as CFDictionary) {
            return thumb
        }

        guard let fullImage = CGImageSourceCreateImageAtIndex(source, 0, nil) else {
            throw VisionOCRError.invalidImage(url.path)
        }
        return downscaleCGImageIfNeeded(fullImage, maxLongEdge: maxLongEdge)
    }

    public static func downscaleCGImageIfNeeded(_ image: CGImage, maxLongEdge: Int = maxLongEdgePixels) -> CGImage {
        let width = image.width
        let height = image.height
        let longest = max(width, height)
        guard longest > maxLongEdge, longest > 0 else {
            return image
        }

        let scale = Double(maxLongEdge) / Double(longest)
        let targetWidth = max(1, Int((Double(width) * scale).rounded()))
        let targetHeight = max(1, Int((Double(height) * scale).rounded()))
        let colorSpace = CGColorSpaceCreateDeviceRGB()

        guard let ctx = CGContext(
            data: nil,
            width: targetWidth,
            height: targetHeight,
            bitsPerComponent: 8,
            bytesPerRow: 0,
            space: colorSpace,
            bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
        ) else {
            return image
        }

        ctx.interpolationQuality = .high
        ctx.draw(image, in: CGRect(x: 0, y: 0, width: targetWidth, height: targetHeight))
        return ctx.makeImage() ?? image
    }

    /// Exposed for unit testing PDF rasterization cap, DPI scaling, and rotation normalization.
    public static func rasterizePDFPages(url: URL, dpi: Int = minimumDPI) throws -> [(page: Int, image: CGImage)] {
        guard let document = PDFDocument(url: url) else {
            throw VisionOCRError.invalidPDF(url.path)
        }
        let effectiveDPI = max(dpi, minimumDPI)
        let totalPages = min(document.pageCount, maxPDFPages)
        var rendered: [(page: Int, image: CGImage)] = []
        rendered.reserveCapacity(totalPages)

        for idx in 0..<totalPages {
            let entry: (page: Int, image: CGImage)? = try autoreleasepool {
                guard let page = document.page(at: idx) else { return nil }
                let image = try rasterizePDFPage(page, url: url, dpi: effectiveDPI)
                return (page: idx + 1, image: image)
            }
            if let entry {
                rendered.append(entry)
            }
        }
        return rendered
    }

    private static func rasterizePDFPage(_ page: PDFPage, url: URL, dpi: Int) throws -> CGImage {
        let rawBox = page.bounds(for: .mediaBox)
        let displayTransform = page.transform(for: .mediaBox)
        let uprightBox = rawBox.applying(displayTransform).standardized

        let baseScale = CGFloat(dpi) / 72.0
        var pixelW = max(1.0, uprightBox.width * baseScale)
        var pixelH = max(1.0, uprightBox.height * baseScale)

        let longest = max(pixelW, pixelH)
        if longest > CGFloat(maxLongEdgePixels) {
            let clamp = CGFloat(maxLongEdgePixels) / longest
            pixelW *= clamp
            pixelH *= clamp
        }

        let widthPx = max(1, Int(pixelW.rounded()))
        let heightPx = max(1, Int(pixelH.rounded()))
        let colorSpace = CGColorSpaceCreateDeviceRGB()
        guard let ctx = CGContext(
            data: nil,
            width: widthPx,
            height: heightPx,
            bitsPerComponent: 8,
            bytesPerRow: 0,
            space: colorSpace,
            bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
        ) else {
            throw VisionOCRError.invalidPDF(url.path)
        }

        ctx.setFillColor(CGColor(red: 1, green: 1, blue: 1, alpha: 1))
        ctx.fill(CGRect(x: 0, y: 0, width: widthPx, height: heightPx))
        ctx.saveGState()
        let scaleX = CGFloat(widthPx) / max(1.0, uprightBox.width)
        let scaleY = CGFloat(heightPx) / max(1.0, uprightBox.height)
        if let cgPage = page.pageRef {
            // drawPDFPage renders raw page coordinates so displayTransform applies /Rotate exactly once.
            ctx.scaleBy(x: scaleX, y: scaleY)
            ctx.translateBy(x: -uprightBox.origin.x, y: -uprightBox.origin.y)
            ctx.concatenate(displayTransform)
            ctx.drawPDFPage(cgPage)
        } else {
            // PDFPage.draw(with:to:) internally applies /Rotate and mediaBox origin translation.
            ctx.scaleBy(x: scaleX, y: scaleY)
            page.draw(with: .mediaBox, to: ctx)
        }
        ctx.restoreGState()

        guard let cgImage = ctx.makeImage() else {
            throw VisionOCRError.invalidPDF(url.path)
        }
        return cgImage
    }

    private static func recognizePDF(
        url: URL,
        dpi: Int,
        request: VNRecognizeTextRequest
    ) throws -> [VisionOCRPageResult] {
        guard let document = PDFDocument(url: url) else {
            throw VisionOCRError.invalidPDF(url.path)
        }
        let effectiveDPI = max(dpi, minimumDPI)
        let totalPages = min(document.pageCount, maxPDFPages)
        var results: [VisionOCRPageResult] = []
        results.reserveCapacity(totalPages)

        for idx in 0..<totalPages {
            let pageResult: VisionOCRPageResult? = try autoreleasepool {
                guard let page = document.page(at: idx) else { return nil }
                let cgImage = try rasterizePDFPage(page, url: url, dpi: effectiveDPI)
                let (text, confidence) = try performOCR(on: cgImage, request: request)
                return VisionOCRPageResult(page: idx + 1, text: text, confidence: confidence)
            }
            if let pageResult {
                results.append(pageResult)
            }
        }
        return results
    }

    private static func performOCR(
        on cgImage: CGImage,
        request: VNRecognizeTextRequest
    ) throws -> (String, Double) {
        let handler = VNImageRequestHandler(cgImage: cgImage, options: [:])
        try handler.perform([request])

        let observations = request.results ?? []
        var lines: [String] = []
        var confidenceSum: Double = 0
        var confidenceCount: Int = 0

        for obs in observations {
            if let candidate = obs.topCandidates(1).first {
                lines.append(candidate.string)
                confidenceSum += Double(candidate.confidence)
                confidenceCount += 1
            }
        }

        let avgConfidence = confidenceCount > 0 ? (confidenceSum / Double(confidenceCount)) : 0.0
        let roundedConfidence = (avgConfidence * 10000.0).rounded() / 10000.0
        return (lines.joined(separator: "\n"), roundedConfidence)
    }

    public static func extractPDFText(files: [String]) -> PDFTextResponse {
        var fileResults: [PDFTextFileResult] = []
        fileResults.reserveCapacity(files.count)

        for rawPath in files {
            do {
                let expandedPath = (rawPath as NSString).expandingTildeInPath
                guard FileManager.default.isReadableFile(atPath: expandedPath) else {
                    throw VisionOCRError.unreadableFile(rawPath)
                }
                let url = URL(fileURLWithPath: expandedPath)
                guard let document = PDFDocument(url: url) else {
                    throw VisionOCRError.invalidPDF(rawPath)
                }
                let totalPages = min(document.pageCount, maxPDFPages)
                var pageTexts: [String] = []
                pageTexts.reserveCapacity(totalPages)
                for idx in 0..<totalPages {
                    let piece: String? = autoreleasepool {
                        document.page(at: idx)?.string
                    }
                    if let piece, !piece.isEmpty {
                        pageTexts.append(piece)
                    }
                }
                let combined = pageTexts.joined(separator: "\n")
                let nonWs = combined.unicodeScalars.reduce(into: 0) { count, scalar in
                    if !CharacterSet.whitespacesAndNewlines.contains(scalar) {
                        count += 1
                    }
                }
                fileResults.append(
                    PDFTextFileResult(
                        file: rawPath,
                        ok: true,
                        error: nil,
                        pages: totalPages,
                        text: combined,
                        nonWhitespaceChars: nonWs
                    )
                )
            } catch {
                fileResults.append(
                    PDFTextFileResult(
                        file: rawPath,
                        ok: false,
                        error: error.localizedDescription,
                        pages: 0,
                        text: "",
                        nonWhitespaceChars: 0
                    )
                )
            }
        }

        let anySucceeded = fileResults.contains { $0.ok }
        return PDFTextResponse(ok: anySucceeded, results: fileResults)
    }
}

public struct PDFTextFileResult: Codable, Sendable {
    public let file: String
    public let ok: Bool
    public let error: String?
    public let pages: Int
    public let text: String
    public let nonWhitespaceChars: Int

    enum CodingKeys: String, CodingKey {
        case file
        case ok
        case error
        case pages
        case text
        case nonWhitespaceChars = "non_whitespace_chars"
    }

    public init(
        file: String,
        ok: Bool,
        error: String?,
        pages: Int,
        text: String,
        nonWhitespaceChars: Int
    ) {
        self.file = file
        self.ok = ok
        self.error = error
        self.pages = pages
        self.text = text
        self.nonWhitespaceChars = nonWhitespaceChars
    }
}

public struct PDFTextResponse: Codable, Sendable {
    public let ok: Bool
    public let results: [PDFTextFileResult]

    public init(ok: Bool, results: [PDFTextFileResult]) {
        self.ok = ok
        self.results = results
    }
}
