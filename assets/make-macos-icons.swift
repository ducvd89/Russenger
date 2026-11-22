import AppKit
import ImageIO
import UniformTypeIdentifiers

let sRGB = CGColorSpace(name: CGColorSpace.sRGB)!

func color(_ rgb: UInt32, alpha: CGFloat = 1) -> CGColor {
    CGColor(
        colorSpace: sRGB,
        components: [
            CGFloat((rgb >> 16) & 255) / 255,
            CGFloat((rgb >> 8) & 255) / 255,
            CGFloat(rgb & 255) / 255,
            alpha,
        ]
    )!
}

func point(_ x: CGFloat, _ y: CGFloat) -> CGPoint { CGPoint(x: x, y: y) }

func tile() -> CGPath {
    let path = CGMutablePath()
    path.move(to: point(334, 96))
    path.addLine(to: point(690, 96))
    path.addCurve(to: point(928, 334), control1: point(858, 96), control2: point(928, 166))
    path.addLine(to: point(928, 690))
    path.addCurve(to: point(690, 928), control1: point(928, 858), control2: point(858, 928))
    path.addLine(to: point(334, 928))
    path.addCurve(to: point(96, 690), control1: point(166, 928), control2: point(96, 858))
    path.addLine(to: point(96, 334))
    path.addCurve(to: point(334, 96), control1: point(96, 166), control2: point(166, 96))
    path.closeSubpath()
    return path
}

func speechBubble(x: CGFloat, y: CGFloat, width: CGFloat, height: CGFloat, facesRight: Bool) -> CGPath {
    let path = CGMutablePath()
    let radius = height * 0.41
    let right = x + width
    let bottom = y + height
    path.move(to: point(x + radius, y))
    path.addLine(to: point(right - radius, y))
    path.addQuadCurve(to: point(right, y + radius), control: point(right, y))
    path.addLine(to: point(right, bottom - radius))
    path.addQuadCurve(to: point(right - radius, bottom), control: point(right, bottom))
    path.addLine(to: point(x + width * 0.41, bottom))
    path.addLine(to: point(x + width * 0.18, bottom + 43))
    path.addQuadCurve(to: point(x + width * 0.14, bottom + 33), control: point(x + width * 0.14, bottom + 55))
    path.addLine(to: point(x + width * 0.14, bottom - 14))
    path.addQuadCurve(to: point(x, bottom - radius), control: point(x, bottom - 47))
    path.addLine(to: point(x, y + radius))
    path.addQuadCurve(to: point(x + radius, y), control: point(x, y))
    path.closeSubpath()
    var flip = CGAffineTransform(a: -1, b: 0, c: 0, d: 1, tx: x + right, ty: 0)
    return facesRight ? path.copy(using: &flip)! : path
}

func fill(_ path: CGPath, in ctx: CGContext, colors: [UInt32], from start: CGPoint, to end: CGPoint) {
    let gradient = CGGradient(colorsSpace: sRGB, colors: colors.map { color($0) } as CFArray, locations: nil)!
    ctx.saveGState()
    ctx.addPath(path)
    ctx.clip()
    ctx.drawLinearGradient(gradient, start: start, end: end, options: [.drawsBeforeStartLocation, .drawsAfterEndLocation])
    ctx.restoreGState()
}

let front = speechBubble(x: 219, y: 267, width: 446, height: 287, facesRight: false)
let back = speechBubble(x: 427, y: 491, width: 374, height: 229, facesRight: true)

func facebookLetter() -> CGPath {
    let path = CGMutablePath()
    path.move(to: point(653, 680))
    path.addLine(to: point(653, 619))
    path.addLine(to: point(629, 619))
    path.addLine(to: point(629, 592))
    path.addLine(to: point(653, 592))
    path.addLine(to: point(653, 578))
    path.addCurve(to: point(696, 536), control1: point(653, 551), control2: point(667, 536))
    path.addQuadCurve(to: point(722, 539), control: point(711, 536))
    path.addLine(to: point(722, 563))
    path.addLine(to: point(707, 563))
    path.addQuadCurve(to: point(686, 582), control: point(686, 563))
    path.addLine(to: point(686, 592))
    path.addLine(to: point(719, 592))
    path.addLine(to: point(715, 619))
    path.addLine(to: point(686, 619))
    path.addLine(to: point(686, 680))
    path.closeSubpath()
    return path
}

func drawAppIcon(_ ctx: CGContext) {
    let base = tile()
    ctx.saveGState()
    ctx.setShadow(offset: CGSize(width: 0, height: 18), blur: 30, color: color(0x11102B, alpha: 0.43))
    ctx.addPath(base)
    ctx.setFillColor(color(0x17152E))
    ctx.fillPath()
    ctx.restoreGState()
    fill(base, in: ctx, colors: [0x353456, 0x23213D, 0x15162E], from: point(774, 104), to: point(246, 934))

    ctx.saveGState()
    ctx.addPath(base)
    ctx.clip()
    let glow = CGGradient(colorsSpace: sRGB, colors: [
        color(0x9E7BF9, alpha: 0.26),
        color(0x9E7BF9, alpha: 0),
    ] as CFArray, locations: [0, 1])!
    ctx.drawRadialGradient(glow, startCenter: point(797, 691), startRadius: 0, endCenter: point(797, 691), endRadius: 658, options: [])
    ctx.addPath(base)
    ctx.setLineWidth(6)
    ctx.setStrokeColor(color(0xDDD6FF, alpha: 0.19))
    ctx.strokePath()

    ctx.saveGState()
    ctx.setShadow(offset: CGSize(width: 0, height: 17), blur: 32, color: color(0x110D2A, alpha: 0.54))
    ctx.addPath(back)
    ctx.setFillColor(color(0x9873F2))
    ctx.fillPath()
    ctx.restoreGState()

    fill(back, in: ctx, colors: [0xF0CBFF, 0xAA8DF4, 0x8A6EE7], from: point(759, 494), to: point(575, 754))
    ctx.setFillColor(color(0x33245F))
    ctx.addPath(facebookLetter())
    ctx.fillPath()
    ctx.saveGState()
    ctx.setShadow(offset: CGSize(width: 0, height: 14), blur: 22, color: color(0x121330, alpha: 0.42))
    ctx.addPath(front)
    ctx.setFillColor(color(0x88ECDF))
    ctx.fillPath()
    ctx.restoreGState()
    fill(front, in: ctx, colors: [0xCEFFF1, 0x79EADC, 0x55C8DD], from: point(262, 274), to: point(598, 566))

    ctx.setFillColor(color(0x224151, alpha: 0.85))
    for x: CGFloat in [365, 442, 519] {
        ctx.fillEllipse(in: CGRect(x: x - 20, y: 390, width: 40, height: 40))
    }
    ctx.restoreGState()
}

func drawMenuBarIcon(_ ctx: CGContext) {
    // Leave a narrow transparent outline where the two bubbles overlap.
    ctx.translateBy(x: -267, y: -274)
    ctx.scaleBy(x: 1.52, y: 1.52)
    ctx.setFillColor(color(0))
    ctx.addPath(back)
    ctx.fillPath()
    ctx.setBlendMode(.clear)
    ctx.setLineWidth(64)
    ctx.setLineJoin(.round)
    ctx.addPath(front)
    ctx.strokePath()
    ctx.setBlendMode(.normal)
    ctx.addPath(front)
    ctx.fillPath()
}

func writeIcon(_ file: String, size: Int, draw: (CGContext) -> Void) throws {
    let context = CGContext(
        data: nil, width: size, height: size, bitsPerComponent: 8, bytesPerRow: 0,
        space: sRGB, bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
    )!
    context.translateBy(x: 0, y: CGFloat(size))
    context.scaleBy(x: CGFloat(size) / 1024, y: -CGFloat(size) / 1024)
    draw(context)

    let url = URL(fileURLWithPath: file)
    guard let image = context.makeImage(),
          let output = CGImageDestinationCreateWithURL(url as CFURL, UTType.png.identifier as CFString, 1, nil) else {
        throw CocoaError(.fileWriteUnknown, userInfo: [NSURLErrorKey: url])
    }
    CGImageDestinationAddImage(output, image, nil)
    guard CGImageDestinationFinalize(output) else {
        throw CocoaError(.fileWriteUnknown, userInfo: [NSURLErrorKey: url])
    }
}

let folder = URL(fileURLWithPath: CommandLine.arguments[0]).deletingLastPathComponent()
try writeIcon(folder.appendingPathComponent("icon-macos.png").path, size: 1024, draw: drawAppIcon)
try writeIcon(folder.appendingPathComponent("icon-macos-menubar.png").path, size: 36, draw: drawMenuBarIcon)
