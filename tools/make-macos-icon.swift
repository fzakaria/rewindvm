import AppKit
import CoreGraphics
import Foundation

// Renders crates/rewind-app/assets/surf.lunchtime.Rewind.svg's vector artwork
// into a macOS .iconset directory for `iconutil -c icns`.
//
// Usage: swift tools/make-macos-icon.swift <output.iconset>

guard CommandLine.arguments.count == 2 else {
    fputs("usage: swift tools/make-macos-icon.swift <output.iconset>\n", stderr)
    exit(2)
}

let outDir = URL(fileURLWithPath: CommandLine.arguments[1], isDirectory: true)
try FileManager.default.createDirectory(at: outDir, withIntermediateDirectories: true)

func renderIcon(pixels: Int) -> Data {
    let size = CGFloat(pixels)
    let colorSpace = CGColorSpaceCreateDeviceRGB()
    guard let ctx = CGContext(
        data: nil,
        width: pixels,
        height: pixels,
        bitsPerComponent: 8,
        bytesPerRow: pixels * 4,
        space: colorSpace,
        bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
    ) else {
        fatalError("failed to create CGContext")
    }

    // Flip to SVG top-left coordinates scaled to 256x256 viewBox.
    ctx.translateBy(x: 0, y: size)
    ctx.scaleBy(x: size / 256.0, y: -size / 256.0)
    ctx.setAllowsAntialiasing(true)
    ctx.setShouldAntialias(true)

    // Rounded background square: x=8, y=8, w=240, h=240, rx=56
    // Fill #15181d, stroke #2f343c (width 4).
    let rect = CGRect(x: 8, y: 8, width: 240, height: 240)
    let bgPath = CGPath(roundedRect: rect, cornerWidth: 56, cornerHeight: 56, transform: nil)
    ctx.addPath(bgPath)
    ctx.setFillColor(red: 0x15 / 255.0, green: 0x18 / 255.0, blue: 0x1d / 255.0, alpha: 1.0)
    ctx.fillPath()

    ctx.addPath(bgPath)
    ctx.setStrokeColor(red: 0x2f / 255.0, green: 0x34 / 255.0, blue: 0x3c / 255.0, alpha: 1.0)
    ctx.setLineWidth(4.0)
    ctx.strokePath()

    // Double-chevron rewind mark:
    // transform="translate(128 128) scale(7.5) translate(-12 -12)"
    // stroke="#f2a541" stroke-width="2.4" linecap="round" linejoin="round"
    ctx.saveGState()
    ctx.translateBy(x: 128, y: 128)
    ctx.scaleBy(x: 7.5, y: 7.5)
    ctx.translateBy(x: -12, y: -12)

    let chevrons = CGMutablePath()
    chevrons.move(to: CGPoint(x: 11, y: 19))
    chevrons.addLine(to: CGPoint(x: 4, y: 12))
    chevrons.addLine(to: CGPoint(x: 11, y: 5))

    chevrons.move(to: CGPoint(x: 20, y: 19))
    chevrons.addLine(to: CGPoint(x: 13, y: 12))
    chevrons.addLine(to: CGPoint(x: 20, y: 5))

    ctx.addPath(chevrons)
    ctx.setStrokeColor(red: 0xf2 / 255.0, green: 0xa5 / 255.0, blue: 0x41 / 255.0, alpha: 1.0)
    ctx.setLineWidth(2.4)
    ctx.setLineCap(.round)
    ctx.setLineJoin(.round)
    ctx.strokePath()
    ctx.restoreGState()

    guard let image = ctx.makeImage() else {
        fatalError("failed to make CGImage")
    }
    let rep = NSBitmapImageRep(cgImage: image)
    rep.size = NSSize(width: pixels, height: pixels)
    guard let png = rep.representation(using: .png, properties: [:]) else {
        fatalError("failed to encode PNG")
    }
    return png
}

let specs: [(String, Int)] = [
    ("icon_16x16.png", 16),
    ("icon_16x16@2x.png", 32),
    ("icon_32x32.png", 32),
    ("icon_32x32@2x.png", 64),
    ("icon_128x128.png", 128),
    ("icon_128x128@2x.png", 256),
    ("icon_256x256.png", 256),
    ("icon_256x256@2x.png", 512),
    ("icon_512x512.png", 512),
    ("icon_512x512@2x.png", 1024),
]

for (name, pixels) in specs {
    let dest = outDir.appendingPathComponent(name)
    try renderIcon(pixels: pixels).write(to: dest)
}
