// 沿用 App 的圆角方环与放大镜柄，在菜单栏尺寸下去掉底板和渐变。
import AppKit

enum StatusBarIcon {
    static func make() -> NSImage {
        let image = NSImage(size: NSSize(width: 18, height: 18), flipped: false) { _ in
            NSColor.black.setFill()
            let handle = NSBezierPath()
            handle.move(to: NSPoint(x: 11.5, y: 6.5))
            handle.line(to: NSPoint(x: 15.8, y: 2.2))
            handle.lineWidth = 3
            handle.lineCapStyle = .round
            NSColor.black.setStroke()
            handle.stroke()

            let ring = NSBezierPath(roundedRect: NSRect(x: 1, y: 4, width: 13, height: 13), xRadius: 4, yRadius: 4)
            ring.append(NSBezierPath(roundedRect: NSRect(x: 4, y: 7, width: 7, height: 7), xRadius: 2, yRadius: 2))
            ring.windingRule = .evenOdd
            ring.fill()

            // 沿原 Logo 深蓝/浅蓝的右上、左下交界留出弧形断口，单色下仍能辨认两段拼接。
            NSGraphicsContext.saveGraphicsState()
            NSGraphicsContext.current?.cgContext.setBlendMode(.clear)
            let seams = NSBezierPath()
            seams.move(to: NSPoint(x: 11, y: 17.5))
            seams.curve(to: NSPoint(x: 10.4, y: 11.6),
                        controlPoint1: NSPoint(x: 14.6, y: 16.7),
                        controlPoint2: NSPoint(x: 13.7, y: 14.8))
            seams.move(to: NSPoint(x: 4, y: 3.5))
            seams.curve(to: NSPoint(x: 4.6, y: 9.4),
                        controlPoint1: NSPoint(x: 0.4, y: 4.3),
                        controlPoint2: NSPoint(x: 1.3, y: 6.2))
            seams.lineWidth = 1.25
            seams.lineCapStyle = .round
            seams.stroke()
            NSGraphicsContext.restoreGraphicsState()
            return true
        }
        // 模板图随系统外观和菜单选中状态自动着色，保持透明背景。
        image.isTemplate = true
        image.accessibilityDescription = "LLM Inspector"
        return image
    }
}
