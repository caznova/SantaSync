import AVFoundation
import CoreGraphics
import Foundation
import ImageIO
import UniformTypeIdentifiers

/// Sandboxed helper invoked by `ssync-mac-daemon` under `/usr/sbin/taskpolicy -m 256` with a cleared
/// environment. Extracts an oriented first-frame JPEG poster and video geometry in memory without writing
/// temporary files, printing:
/// `<video_width> <video_height> <thumb_width> <thumb_height> <duration_ms> <base64_jpeg>`
@main
struct SsyncVideoThumbMain {
    static func main() async {
        guard CommandLine.arguments.count == 2 else {
            Foundation.exit(2)
        }
        let path = CommandLine.arguments[1]
        let url = URL(fileURLWithPath: path)
        guard
            let values = try? url.resourceValues(forKeys: [.isRegularFileKey, .isSymbolicLinkKey]),
            values.isRegularFile == true,
            values.isSymbolicLink != true
        else {
            Foundation.exit(1)
        }

        let asset = AVURLAsset(
            url: url,
            options: [AVURLAssetPreferPreciseDurationAndTimingKey: false]
        )

        var durationMs: UInt64 = 0
        if let duration = try? await asset.load(.duration),
            duration.isNumeric,
            duration.seconds.isFinite,
            duration.seconds > 0
        {
            durationMs = UInt64((duration.seconds * 1000.0).rounded())
        }

        var videoWidth = 0
        var videoHeight = 0
        if let tracks = try? await asset.loadTracks(withMediaType: .video),
            let track = tracks.first,
            let natural = try? await track.load(.naturalSize),
            let transform = try? await track.load(.preferredTransform)
        {
            let rect = CGRect(origin: .zero, size: natural).applying(transform)
            videoWidth = max(0, Int(abs(rect.width).rounded()))
            videoHeight = max(0, Int(abs(rect.height).rounded()))
        }

        let generator = AVAssetImageGenerator(asset: asset)
        generator.appliesPreferredTrackTransform = true
        generator.maximumSize = CGSize(width: 480, height: 480)
        generator.requestedTimeToleranceBefore = .zero
        generator.requestedTimeToleranceAfter = .positiveInfinity

        let cgImage: CGImage
        if let first = try? await generator.image(at: .zero).image {
            cgImage = first
        } else {
            generator.requestedTimeToleranceBefore = .positiveInfinity
            guard let fallback = try? await generator.image(at: CMTime(seconds: 0.1, preferredTimescale: 600)).image
            else {
                Foundation.exit(1)
            }
            cgImage = fallback
        }

        if videoWidth == 0 || videoHeight == 0 {
            videoWidth = cgImage.width
            videoHeight = cgImage.height
        }

        guard let (jpeg, thumbW, thumbH) = encodeBoundedJPEG(cgImage) else {
            Foundation.exit(1)
        }

        print("\(videoWidth) \(videoHeight) \(thumbW) \(thumbH) \(durationMs) \(jpeg.base64EncodedString())")
    }

    private static func encodeBoundedJPEG(_ image: CGImage) -> (Data, Int, Int)? {
        for (maxDim, quality) in [(480, 0.78), (320, 0.72), (320, 0.56), (240, 0.50)] {
            let candidate = downscaleIfNeeded(image, maxDimension: maxDim) ?? image
            if let data = jpegData(from: candidate, quality: quality),
                !data.isEmpty,
                data.count <= 60 * 1024
            {
                return (data, candidate.width, candidate.height)
            }
        }
        return nil
    }

    private static func downscaleIfNeeded(_ image: CGImage, maxDimension: Int) -> CGImage? {
        let longest = max(image.width, image.height)
        guard longest > maxDimension, maxDimension > 0 else { return image }
        let scale = Double(maxDimension) / Double(longest)
        let w = max(1, Int((Double(image.width) * scale).rounded()))
        let h = max(1, Int((Double(image.height) * scale).rounded()))
        let space = CGColorSpace(name: CGColorSpace.sRGB) ?? CGColorSpaceCreateDeviceRGB()
        guard
            let ctx = CGContext(
                data: nil,
                width: w,
                height: h,
                bitsPerComponent: 8,
                bytesPerRow: 0,
                space: space,
                bitmapInfo: CGImageAlphaInfo.noneSkipLast.rawValue
            )
        else { return nil }
        ctx.interpolationQuality = .high
        ctx.draw(image, in: CGRect(x: 0, y: 0, width: w, height: h))
        return ctx.makeImage()
    }

    private static func jpegData(from image: CGImage, quality: Double) -> Data? {
        let out = NSMutableData()
        guard
            let dest = CGImageDestinationCreateWithData(
                out as CFMutableData,
                UTType.jpeg.identifier as CFString,
                1,
                nil
            )
        else { return nil }
        let props: [CFString: Any] = [
            kCGImageDestinationLossyCompressionQuality: quality
        ]
        CGImageDestinationAddImage(dest, image, props as CFDictionary)
        guard CGImageDestinationFinalize(dest) else { return nil }
        return out as Data
    }
}
