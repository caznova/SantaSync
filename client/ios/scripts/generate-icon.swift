#!/usr/bin/env swift
// iOS supplies the mask. Draw the macOS shield and lock on an opaque, full-bleed gradient.
import AppKit
import CoreGraphics
import Foundation

let output = URL(fileURLWithPath: #filePath).deletingLastPathComponent().deletingLastPathComponent()
    .appendingPathComponent("SsyncIOSApp/SsyncIOS/Resources/Assets.xcassets/AppIcon.appiconset/AppIcon.png")

func rgb(_ r: CGFloat, _ g: CGFloat, _ b: CGFloat, _ a: CGFloat = 1) -> CGColor {
    CGColor(srgbRed: r / 255, green: g / 255, blue: b / 255, alpha: a)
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
            bitmapInfo: CGImageAlphaInfo.noneSkipLast.rawValue)
    else { return nil }
    ctx.setShouldAntialias(true)
    ctx.interpolationQuality = .high

    let body = CGRect(x: 0, y: 0, width: size, height: size)
    ctx.saveGState()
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

guard let data = drawIcon(pixels: 1024) else { exit(1) }
try data.write(to: output, options: .atomic)
