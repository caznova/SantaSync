#!/usr/bin/env swift
// Draws the sSync app icon: a macOS squircle with a sapphire-to-indigo gradient and a white shield
// carrying a lock. Writes the ten PNGs of an .iconset (16…512 pt at 1x and 2x).
//
// Usage: swift macos/scripts/generate-icon.swift <output.iconset>
//        iconutil -c icns <output.iconset> -o AppIcon.icns
import AppKit
import CoreGraphics
import Foundation

let args = CommandLine.arguments
guard args.count == 2 else {
    FileHandle.standardError.write(Data("usage: generate-icon.swift <output.iconset>\n".utf8))
    exit(2)
}
let outDir = URL(fileURLWithPath: args[1], isDirectory: true)
try FileManager.default.createDirectory(at: outDir, withIntermediateDirectories: true)

func rgb(_ r: CGFloat, _ g: CGFloat, _ b: CGFloat, _ a: CGFloat = 1) -> CGColor {
    CGColor(srgbRed: r / 255, green: g / 255, blue: b / 255, alpha: a)
}

/// Continuous-corner ("squircle") rounded rect approximating the macOS Big Sur icon shape.
func squircle(in r: CGRect) -> CGPath {
    let path = CGMutablePath()
    let n: CGFloat = 5  // superellipse exponent
    let steps = 720
    let a = r.width / 2
    let b = r.height / 2
    for i in 0...steps {
        let t = CGFloat(i) / CGFloat(steps) * 2 * .pi
        let c = cos(t)
        let s = sin(t)
        let x = pow(abs(c), 2 / n) * a * (c < 0 ? -1 : 1)
        let y = pow(abs(s), 2 / n) * b * (s < 0 ? -1 : 1)
        let p = CGPoint(x: r.midX + x, y: r.midY + y)
        if i == 0 { path.move(to: p) } else { path.addLine(to: p) }
    }
    path.closeSubpath()
    return path
}

/// A heraldic shield: flat top with softened corners, curving to a point at the bottom.
func shield(center c: CGPoint, width w: CGFloat, height h: CGFloat) -> CGPath {
    let p = CGMutablePath()
    let top = c.y + h / 2
    let bottom = c.y - h / 2
    let left = c.x - w / 2
    let right = c.x + w / 2
    let corner = w * 0.12
    p.move(to: CGPoint(x: c.x, y: top))
    p.addLine(to: CGPoint(x: right - corner, y: top))
    p.addQuadCurve(to: CGPoint(x: right, y: top - corner), control: CGPoint(x: right, y: top))
    p.addLine(to: CGPoint(x: right, y: c.y + h * 0.05))
    p.addCurve(
        to: CGPoint(x: c.x, y: bottom),
        control1: CGPoint(x: right, y: c.y - h * 0.25),
        control2: CGPoint(x: c.x + w * 0.22, y: bottom + h * 0.08))
    p.addCurve(
        to: CGPoint(x: left, y: c.y + h * 0.05),
        control1: CGPoint(x: c.x - w * 0.22, y: bottom + h * 0.08),
        control2: CGPoint(x: left, y: c.y - h * 0.25))
    p.addLine(to: CGPoint(x: left, y: top - corner))
    p.addQuadCurve(to: CGPoint(x: left + corner, y: top), control: CGPoint(x: left, y: top))
    p.closeSubpath()
    return p
}

func drawIcon(pixels: Int) -> Data? {
    let size = CGFloat(pixels)
    let space = CGColorSpace(name: CGColorSpace.sRGB)!
    guard
        let ctx = CGContext(
            data: nil, width: pixels, height: pixels, bitsPerComponent: 8, bytesPerRow: 0, space: space,
            bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue)
    else { return nil }
    ctx.setShouldAntialias(true)
    ctx.interpolationQuality = .high

    // Apple's grid: the shape covers ~80% of the canvas, leaving room for the drop shadow.
    let inset = size * 0.1
    let body = CGRect(x: inset, y: inset, width: size - 2 * inset, height: size - 2 * inset)
    let shape = squircle(in: body)

    // Drop shadow.
    ctx.saveGState()
    ctx.setShadow(offset: CGSize(width: 0, height: -size * 0.012), blur: size * 0.03, color: rgb(0, 0, 0, 0.35))
    ctx.addPath(shape)
    ctx.setFillColor(rgb(30, 50, 140))
    ctx.fillPath()
    ctx.restoreGState()

    // Sapphire (top-left) to indigo (bottom-right) gradient.
    ctx.saveGState()
    ctx.addPath(shape)
    ctx.clip()
    let gradient = CGGradient(
        colorsSpace: space,
        colors: [rgb(38, 132, 255), rgb(36, 84, 220), rgb(72, 46, 178)] as CFArray,
        locations: [0, 0.5, 1])!
    ctx.drawLinearGradient(
        gradient, start: CGPoint(x: body.minX, y: body.maxY), end: CGPoint(x: body.maxX, y: body.minY),
        options: [])
    // Soft top highlight.
    let gloss = CGGradient(
        colorsSpace: space, colors: [rgb(255, 255, 255, 0.22), rgb(255, 255, 255, 0)] as CFArray,
        locations: [0, 1])!
    ctx.drawRadialGradient(
        gloss, startCenter: CGPoint(x: body.midX, y: body.maxY), startRadius: 0,
        endCenter: CGPoint(x: body.midX, y: body.maxY), endRadius: body.height * 0.75, options: [])
    ctx.restoreGState()

    // Inner rim.
    ctx.saveGState()
    ctx.addPath(shape)
    ctx.setStrokeColor(rgb(255, 255, 255, 0.18))
    ctx.setLineWidth(max(1, size * 0.004))
    ctx.strokePath()
    ctx.restoreGState()

    // Shield.
    let center = CGPoint(x: body.midX, y: body.midY - body.height * 0.01)
    let sw = body.width * 0.52
    let sh = body.height * 0.62
    let shieldPath = shield(center: center, width: sw, height: sh)
    ctx.saveGState()
    ctx.setShadow(offset: CGSize(width: 0, height: -size * 0.01), blur: size * 0.025, color: rgb(10, 10, 60, 0.4))
    ctx.addPath(shieldPath)
    ctx.setFillColor(rgb(255, 255, 255))
    ctx.fillPath()
    ctx.restoreGState()
    // Subtle vertical shading on the shield.
    ctx.saveGState()
    ctx.addPath(shieldPath)
    ctx.clip()
    let shade = CGGradient(
        colorsSpace: space, colors: [rgb(255, 255, 255, 0), rgb(200, 210, 255, 0.45)] as CFArray,
        locations: [0, 1])!
    ctx.drawLinearGradient(
        shade, start: CGPoint(x: center.x, y: center.y + sh / 2), end: CGPoint(x: center.x, y: center.y - sh / 2),
        options: [])
    ctx.restoreGState()

    // Lock: body plus shackle, in the gradient's indigo.
    let lockColor = rgb(44, 70, 196)
    let lw = sw * 0.44
    let lh = lw * 0.78
    let lockCenter = CGPoint(x: center.x, y: center.y - sh * 0.08)
    let lockBody = CGRect(x: lockCenter.x - lw / 2, y: lockCenter.y - lh / 2, width: lw, height: lh)
    ctx.addPath(CGPath(roundedRect: lockBody, cornerWidth: lw * 0.16, cornerHeight: lw * 0.16, transform: nil))
    ctx.setFillColor(lockColor)
    ctx.fillPath()

    let shackleR = lw * 0.29
    let shackleW = lw * 0.13
    let shackle = CGMutablePath()
    let baseY = lockBody.maxY
    shackle.move(to: CGPoint(x: lockCenter.x - shackleR, y: baseY))
    shackle.addLine(to: CGPoint(x: lockCenter.x - shackleR, y: baseY + shackleR * 0.55))
    shackle.addArc(
        center: CGPoint(x: lockCenter.x, y: baseY + shackleR * 0.55), radius: shackleR, startAngle: .pi,
        endAngle: 0, clockwise: true)
    shackle.addLine(to: CGPoint(x: lockCenter.x + shackleR, y: baseY))
    ctx.addPath(shackle)
    ctx.setStrokeColor(lockColor)
    ctx.setLineWidth(shackleW)
    ctx.setLineCap(.butt)
    ctx.strokePath()

    // Keyhole.
    if pixels >= 32 {
        let kr = lw * 0.09
        let kc = CGPoint(x: lockCenter.x, y: lockCenter.y + lh * 0.08)
        ctx.setFillColor(rgb(255, 255, 255))
        ctx.fillEllipse(in: CGRect(x: kc.x - kr, y: kc.y - kr, width: 2 * kr, height: 2 * kr))
        ctx.fill(CGRect(x: kc.x - kr * 0.45, y: kc.y - lh * 0.28, width: kr * 0.9, height: lh * 0.28))
    }

    guard let image = ctx.makeImage() else { return nil }
    let rep = NSBitmapImageRep(cgImage: image)
    return rep.representation(using: .png, properties: [:])
}

let sizes: [(points: Int, scale: Int)] = [
    (16, 1), (16, 2), (32, 1), (32, 2), (128, 1), (128, 2), (256, 1), (256, 2), (512, 1), (512, 2),
]
var written = 0
for (points, scale) in sizes {
    let pixels = points * scale
    let name = scale == 1 ? "icon_\(points)x\(points).png" : "icon_\(points)x\(points)@2x.png"
    guard let data = drawIcon(pixels: pixels) else {
        FileHandle.standardError.write(Data("failed to draw \(name)\n".utf8))
        exit(1)
    }
    try data.write(to: outDir.appendingPathComponent(name))
    written += 1
}
print("wrote \(written) icons to \(outDir.path)")
