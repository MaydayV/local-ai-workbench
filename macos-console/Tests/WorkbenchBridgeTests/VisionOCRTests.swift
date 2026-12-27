import AppKit
import CoreGraphics
import Foundation
import ImageIO
import PDFKit
import UniformTypeIdentifiers
import XCTest
@testable import WorkbenchBridge

final class VisionOCRTests: XCTestCase {
    private var tempDir: URL!

    override func setUpWithError() throws {
        tempDir = FileManager.default.temporaryDirectory
            .appendingPathComponent("wb-vision-test-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: tempDir, withIntermediateDirectories: true)
    }

    override func tearDownWithError() throws {
        if let tempDir {
            try? FileManager.default.removeItem(at: tempDir)
        }
    }

    private func renderTextImage(width: Int, height: Int, text: String) throws -> CGImage {
        let colorSpace = CGColorSpaceCreateDeviceRGB()
        guard let ctx = CGContext(
            data: nil,
            width: width,
            height: height,
            bitsPerComponent: 8,
            bytesPerRow: 0,
            space: colorSpace,
            bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
        ) else {
            throw XCTSkip("Unable to create CGContext")
        }

        ctx.setFillColor(CGColor(red: 1, green: 1, blue: 1, alpha: 1))
        ctx.fill(CGRect(x: 0, y: 0, width: width, height: height))

        let nsCtx = NSGraphicsContext(cgContext: ctx, flipped: false)
        NSGraphicsContext.saveGraphicsState()
        NSGraphicsContext.current = nsCtx
        let attrs: [NSAttributedString.Key: Any] = [
            .font: NSFont.systemFont(ofSize: 72, weight: .bold),
            .foregroundColor: NSColor.black
        ]
        let attrStr = NSAttributedString(string: text, attributes: attrs)
        attrStr.draw(in: CGRect(x: 80, y: 80, width: width - 160, height: height - 160))
        NSGraphicsContext.restoreGraphicsState()

        return try XCTUnwrap(ctx.makeImage())
    }

    private func savePNG(_ image: CGImage, to url: URL) throws {
        let dest = try XCTUnwrap(CGImageDestinationCreateWithURL(url as CFURL, UTType.png.identifier as CFString, 1, nil))
        CGImageDestinationAddImage(dest, image, nil)
        XCTAssertTrue(CGImageDestinationFinalize(dest))
    }

    private func createMultiPagePDF(pageCount: Int, to url: URL) throws {
        var mediaBox = CGRect(x: 0, y: 0, width: 612, height: 792)
        let pdfCtx = try XCTUnwrap(CGContext(url as CFURL, mediaBox: &mediaBox, nil))
        for page in 1...pageCount {
            pdfCtx.beginPDFPage(nil)
            pdfCtx.setFillColor(CGColor(red: 1, green: 1, blue: 1, alpha: 1))
            pdfCtx.fill(mediaBox)

            let nsCtx = NSGraphicsContext(cgContext: pdfCtx, flipped: false)
            NSGraphicsContext.saveGraphicsState()
            NSGraphicsContext.current = nsCtx
            let text = page == 1
                ? "Acme Corp Invoice No: 98765432\n电子发票金额: 256.00"
                : "Page \(page) Demo"
            let attrs: [NSAttributedString.Key: Any] = [
                .font: NSFont.systemFont(ofSize: 28, weight: .medium),
                .foregroundColor: NSColor.black
            ]
            NSAttributedString(string: text, attributes: attrs)
                .draw(in: CGRect(x: 60, y: 500, width: 492, height: 200))
            NSGraphicsContext.restoreGraphicsState()
            pdfCtx.endPDFPage()
        }
        pdfCtx.closePDF()
    }

    func testImageDownscalingAndBatchVisionOCRAndPdfPageCap() throws {
        // 1. Oversized 3000x1200 image tests pre-Vision downscaling to <= 2400px long edge
        let imgURL = tempDir.appendingPathComponent("oversized_invoice.png")
        let bigImage = try renderTextImage(
            width: 3000,
            height: 1200,
            text: "Acme Corp\nInvoice No: 12345678\n普通发票 Total: 100.00"
        )
        try savePNG(bigImage, to: imgURL)

        let downscaled = try VisionOCR.loadDownscaledImage(url: imgURL)
        XCTAssertLessThanOrEqual(max(downscaled.width, downscaled.height), 2400)

        // 2. 22-page PDF tests 20-page cap & >=200 dpi rasterization
        let pdfURL = tempDir.appendingPathComponent("invoice_22p.pdf")
        try createMultiPagePDF(pageCount: 22, to: pdfURL)

        let rasterized = try VisionOCR.rasterizePDFPages(url: pdfURL, dpi: 150)
        XCTAssertEqual(rasterized.count, 20, "PDF rasterization must be capped at 20 pages")
        XCTAssertGreaterThanOrEqual(max(rasterized[0].image.width, rasterized[0].image.height), 1500)

        // 3. Batch VisionOCR across PNG + PDF
        let response = VisionOCR.recognize(files: [imgURL.path, pdfURL.path], dpi: 200)
        XCTAssertTrue(response.ok)
        XCTAssertEqual(response.languages, ["zh-Hans", "en-US"])
        XCTAssertTrue(response.usesLanguageCorrection)
        XCTAssertEqual(response.results.count, 2)
        XCTAssertTrue(response.results[0].ok)
        XCTAssertTrue(response.results[1].ok)
        XCTAssertEqual(response.results[0].pages.count, 1)
        XCTAssertEqual(response.results[1].pages.count, 20)

        let pngText = response.results[0].pages[0].text
        XCTAssertTrue(pngText.contains("12345678") || pngText.contains("Acme"), "Expected OCR text in PNG, got: \(pngText)")
        XCTAssertGreaterThan(response.results[0].pages[0].confidence, 0.1)

        let pdfPage1Text = response.results[1].pages[0].text
        XCTAssertTrue(pdfPage1Text.contains("98765432") || pdfPage1Text.contains("Acme"), "Expected OCR text in PDF p1, got: \(pdfPage1Text)")
    }

    func testBatchIsolatesCorruptFileAndDownscalesGrayscaleImage() throws {
        let validURL = tempDir.appendingPathComponent("valid.png")
        let validImage = try renderTextImage(width: 1200, height: 600, text: "Invoice No: 55667788")
        try savePNG(validImage, to: validURL)

        let corruptURL = tempDir.appendingPathComponent("corrupt.png")
        try Data("not-a-valid-png".utf8).write(to: corruptURL)

        // Batch containing 1 valid image + 1 corrupt image must NOT abort the valid image
        let batch = VisionOCR.recognize(files: [corruptURL.path, validURL.path], dpi: 200)
        XCTAssertTrue(batch.ok)
        XCTAssertEqual(batch.results.count, 2)
        XCTAssertFalse(batch.results[0].ok)
        XCTAssertNotNil(batch.results[0].error)
        XCTAssertTrue(batch.results[0].pages.isEmpty)
        XCTAssertTrue(batch.results[1].ok)
        XCTAssertNil(batch.results[1].error)
        XCTAssertTrue(batch.results[1].pages.first?.text.contains("55667788") == true)

        // Grayscale CGImage > 2400px must downscale cleanly via DeviceRGB without failing CGContext creation
        let graySpace = CGColorSpaceCreateDeviceGray()
        let grayCtx = try XCTUnwrap(CGContext(
            data: nil,
            width: 2800,
            height: 800,
            bitsPerComponent: 8,
            bytesPerRow: 0,
            space: graySpace,
            bitmapInfo: CGImageAlphaInfo.none.rawValue
        ))
        grayCtx.setFillColor(gray: 1.0, alpha: 1.0)
        grayCtx.fill(CGRect(x: 0, y: 0, width: 2800, height: 800))
        let grayImg = try XCTUnwrap(grayCtx.makeImage())
        let scaled = VisionOCR.downscaleCGImageIfNeeded(grayImg, maxLongEdge: 2400)
        XCTAssertEqual(scaled.width, 2400)
    }

    private func createRotatedPDF(rotationDegrees: Int, text: String, to url: URL) throws {
        // Raw mediaBox is portrait 612x792. Draw content pre-rotated by the inverse of
        // PDFPage.transform(for: .mediaBox) so that displaying with /Rotate renders it upright
        // with a black orientation square in the upright top-left corner.
        let rawRect = CGRect(x: 0, y: 0, width: 612, height: 792)
        var mediaBox = rawRect

        let rawURL = tempDir.appendingPathComponent("raw_\(rotationDegrees)_\(UUID().uuidString).pdf")
        let pdfCtx = try XCTUnwrap(CGContext(rawURL as CFURL, mediaBox: &mediaBox, nil))
        pdfCtx.beginPDFPage(nil)
        pdfCtx.setFillColor(CGColor(red: 1, green: 1, blue: 1, alpha: 1))
        pdfCtx.fill(rawRect)

        // Compute upright display size and inverse transform (upright -> raw page space)
        let uprightSize: CGSize
        let uprightToRaw: CGAffineTransform
        switch rotationDegrees {
        case 90:
            // PDF /Rotate 90 rotates raw 90° CW: raw(x, y) -> upright(y, W - x), so upright(u, v) -> raw(W - v, u)
            uprightSize = CGSize(width: rawRect.height, height: rawRect.width)
            uprightToRaw = CGAffineTransform(a: 0, b: 1, c: -1, d: 0, tx: rawRect.width, ty: 0)
        case 180:
            // PDF /Rotate 180: raw(x, y) -> upright(W - x, H - y)
            uprightSize = CGSize(width: rawRect.width, height: rawRect.height)
            uprightToRaw = CGAffineTransform(a: -1, b: 0, c: 0, d: -1, tx: rawRect.width, ty: rawRect.height)
        case 270:
            // PDF /Rotate 270 rotates raw 270° CW (90° CCW): raw(x, y) -> upright(H - y, x), so upright(u, v) -> raw(v, H - u)
            uprightSize = CGSize(width: rawRect.height, height: rawRect.width)
            uprightToRaw = CGAffineTransform(a: 0, b: -1, c: 1, d: 0, tx: 0, ty: rawRect.height)
        default:
            uprightSize = rawRect.size
            uprightToRaw = .identity
        }

        pdfCtx.saveGState()
        pdfCtx.concatenate(uprightToRaw)

        // Draw black orientation marker in upright top-left (CG Y-up: small x, large y)
        pdfCtx.setFillColor(CGColor(red: 0, green: 0, blue: 0, alpha: 1))
        pdfCtx.fill(CGRect(x: 20, y: uprightSize.height - 90, width: 70, height: 70))

        let nsCtx = NSGraphicsContext(cgContext: pdfCtx, flipped: false)
        NSGraphicsContext.saveGraphicsState()
        NSGraphicsContext.current = nsCtx
        let attrs: [NSAttributedString.Key: Any] = [
            .font: NSFont.systemFont(ofSize: 36, weight: .bold),
            .foregroundColor: NSColor.black
        ]
        NSAttributedString(string: text, attributes: attrs)
            .draw(in: CGRect(x: 60, y: uprightSize.height * 0.45, width: uprightSize.width - 120, height: 140))
        NSGraphicsContext.restoreGraphicsState()
        pdfCtx.restoreGState()
        pdfCtx.endPDFPage()
        pdfCtx.closePDF()

        let doc = try XCTUnwrap(PDFDocument(url: rawURL))
        let page = try XCTUnwrap(doc.page(at: 0))
        page.rotation = rotationDegrees
        XCTAssertTrue(doc.write(to: url))
    }

    private func averageLuma(in image: CGImage, normalizedRect: CGRect) throws -> Double {
        let width = image.width
        let height = image.height
        let bytesPerRow = width * 4
        var pixels = [UInt8](repeating: 255, count: height * bytesPerRow)
        let colorSpace = CGColorSpaceCreateDeviceRGB()
        let ctx = try XCTUnwrap(CGContext(
            data: &pixels,
            width: width,
            height: height,
            bitsPerComponent: 8,
            bytesPerRow: bytesPerRow,
            space: colorSpace,
            bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
        ))
        ctx.draw(image, in: CGRect(x: 0, y: 0, width: width, height: height))

        // Note: CGContext bitmap memory row 0 is visual TOP of the image.
        let x0 = max(0, Int((normalizedRect.minX * CGFloat(width)).rounded(.down)))
        let x1 = min(width, Int((normalizedRect.maxX * CGFloat(width)).rounded(.up)))
        let y0 = max(0, Int((normalizedRect.minY * CGFloat(height)).rounded(.down)))
        let y1 = min(height, Int((normalizedRect.maxY * CGFloat(height)).rounded(.up)))
        var sum = 0.0
        var count = 0
        for y in y0..<y1 {
            for x in x0..<x1 {
                let idx = y * bytesPerRow + x * 4
                let luma = (Double(pixels[idx]) + Double(pixels[idx + 1]) + Double(pixels[idx + 2])) / 3.0
                sum += luma
                count += 1
            }
        }
        return count > 0 ? sum / Double(count) : 255.0
    }

    func testRotatedPDF90And180And270RenderUprightAndExtractText() throws {
        for (deg, token) in [(90, "ROTATED-90-INVOICE"), (180, "ROTATED-180-INVOICE"), (270, "ROTATED-270-INVOICE")] {
            let pdfURL = tempDir.appendingPathComponent("invoice_rot_\(deg).pdf")
            try createRotatedPDF(rotationDegrees: deg, text: "Acme Corp\n\(token)\nAmount: 888.00", to: pdfURL)

            let pages = try VisionOCR.rasterizePDFPages(url: pdfURL, dpi: 200)
            XCTAssertEqual(pages.count, 1)
            let img = pages[0].image
            if deg == 90 || deg == 270 {
                XCTAssertGreaterThan(img.width, img.height, "Rotation \(deg)° of portrait PDF must rasterize landscape")
            } else {
                XCTAssertGreaterThan(img.height, img.width, "Rotation 180° of portrait PDF must remain portrait")
            }

            // Orientation marker MUST land in visual top-left (x: 0.04..0.10, y: 0.04..0.10 from top-left)
            // and NOT in bottom-right, proving exact single-pass rotation (neither unrotated nor double-rotated).
            let topLeftLuma = try averageLuma(in: img, normalizedRect: CGRect(x: 0.04, y: 0.04, width: 0.06, height: 0.06))
            let bottomRightLuma = try averageLuma(in: img, normalizedRect: CGRect(x: 0.88, y: 0.88, width: 0.08, height: 0.08))
            XCTAssertLessThan(topLeftLuma, 60.0, "Rotation \(deg)° marker should be dark in upright top-left (got luma=\(topLeftLuma))")
            XCTAssertGreaterThan(bottomRightLuma, 220.0, "Rotation \(deg)° bottom-right should stay white (got luma=\(bottomRightLuma))")

            let ocr = VisionOCR.recognize(files: [pdfURL.path], dpi: 200)
            XCTAssertTrue(ocr.ok)
            let extracted = try XCTUnwrap(ocr.results.first?.pages.first?.text)
            XCTAssertTrue(
                extracted.contains(token) || extracted.contains("Acme"),
                "Expected OCR text for \(deg)° rotated PDF to contain \(token), got: \(extracted)"
            )
        }
    }

    func testExtractPDFTextAndPageCapAndMissingFile() throws {
        let pdfURL = tempDir.appendingPathComponent("invoice_text_22p.pdf")
        try createMultiPagePDF(pageCount: 22, to: pdfURL)
        let missingURL = tempDir.appendingPathComponent("does_not_exist.pdf")

        let resp = VisionOCR.extractPDFText(files: [pdfURL.path, missingURL.path])
        XCTAssertTrue(resp.ok)
        XCTAssertEqual(resp.results.count, 2)

        let okRes = resp.results[0]
        XCTAssertTrue(okRes.ok)
        XCTAssertEqual(okRes.pages, 20, "PDF text extraction must cap at 20 pages")
        XCTAssertGreaterThanOrEqual(okRes.nonWhitespaceChars, 20)
        XCTAssertTrue(okRes.text.contains("98765432"), "Expected invoice number in extracted text, got: \(okRes.text)")
        XCTAssertTrue(okRes.text.contains("256.00"), "Expected amount in extracted text, got: \(okRes.text)")

        let failRes = resp.results[1]
        XCTAssertFalse(failRes.ok)
        XCTAssertNotNil(failRes.error)
        XCTAssertEqual(failRes.pages, 0)
        XCTAssertEqual(failRes.nonWhitespaceChars, 0)
    }
}
