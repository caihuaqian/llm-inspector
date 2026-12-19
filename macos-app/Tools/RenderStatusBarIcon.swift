// 从矢量源生成 Retina 菜单模板图，并可选导出深浅背景预览。
import AppKit

@main
enum RenderStatusBarIcon {
    static func bitmap(width: Int, height: Int, scale: CGFloat,
                       draw: () -> Void) throws -> NSBitmapImageRep {
        guard let bitmap = NSBitmapImageRep(bitmapDataPlanes: nil, pixelsWide: width, pixelsHigh: height,
                                           bitsPerSample: 8, samplesPerPixel: 4, hasAlpha: true,
                                           isPlanar: false, colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0),
              let context = NSGraphicsContext(bitmapImageRep: bitmap) else {
            throw NSError(domain: "LLMInspector", code: 1, userInfo: [NSLocalizedDescriptionKey: "无法建立图标画布"])
        }
        NSGraphicsContext.saveGraphicsState()
        NSGraphicsContext.current = context
        context.cgContext.scaleBy(x: scale, y: scale)
        draw()
        NSGraphicsContext.restoreGraphicsState()
        return bitmap
    }

    static func write(_ bitmap: NSBitmapImageRep, path: String) throws {
        guard let png = bitmap.representation(using: .png, properties: [:]) else {
            throw NSError(domain: "LLMInspector", code: 2, userInfo: [NSLocalizedDescriptionKey: "无法导出图标"])
        }
        try png.write(to: URL(fileURLWithPath: path), options: .atomic)
    }

    static func main() throws {
        guard CommandLine.arguments.count >= 2 else {
            throw NSError(domain: "LLMInspector", code: 3, userInfo: [NSLocalizedDescriptionKey: "需要指定 PNG 输出路径"])
        }
        let icon = StatusBarIcon.make()
        icon.isTemplate = false
        try write(bitmap(width: 36, height: 36, scale: 2) {
            icon.draw(in: NSRect(x: 0, y: 0, width: 18, height: 18))
        }, path: CommandLine.arguments[1])

        if CommandLine.arguments.count >= 3 {
            let white = NSImage(size: NSSize(width: 18, height: 18), flipped: false) { bounds in
                icon.draw(in: bounds)
                NSColor.white.setFill()
                bounds.fill(using: .sourceIn)
                return true
            }
            try write(bitmap(width: 480, height: 160, scale: 1) {
                NSColor.white.setFill()
                NSRect(x: 0, y: 0, width: 240, height: 160).fill()
                NSColor(calibratedWhite: 0.12, alpha: 1).setFill()
                NSRect(x: 240, y: 0, width: 240, height: 160).fill()
                icon.draw(in: NSRect(x: 40, y: 32, width: 96, height: 96))
                icon.draw(in: NSRect(x: 180, y: 71, width: 18, height: 18))
                white.draw(in: NSRect(x: 280, y: 32, width: 96, height: 96))
                white.draw(in: NSRect(x: 420, y: 71, width: 18, height: 18))
            }, path: CommandLine.arguments[2])
        }
    }
}
