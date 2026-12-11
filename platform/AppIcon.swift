import AppKit
import SwiftUI

/// Render the shared brand mark at the sizes required by the macOS icon compiler.
@main
struct AppIcon {
    @MainActor static func main() throws {
        let directory = URL(fileURLWithPath: CommandLine.arguments[1], isDirectory: true)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        for size in [16, 32, 128, 256, 512] {
            for scale in [1, 2] {
                let mark = BrandMark().frame(width: CGFloat(size) * 0.88, height: CGFloat(size) * 0.88)
                    .frame(width: CGFloat(size), height: CGFloat(size))
                let renderer = ImageRenderer(content: mark)
                renderer.scale = CGFloat(scale)
                guard let image = renderer.cgImage,
                      let data = NSBitmapImageRep(cgImage: image).representation(using: .png, properties: [:]) else {
                    throw CocoaError(.fileWriteUnknown)
                }
                let filename = "icon_\(size)x\(size)\(scale == 2 ? "@2x" : "").png"
                try data.write(to: directory.appendingPathComponent(filename))
            }
        }
    }
}
