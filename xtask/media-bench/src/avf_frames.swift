// The bench's second oracle for frame identity: which frame the operating system's own
// media stack (AVFoundation) shows at each time. `avf_frames <file> <ms>...` prints one line
// per time: the time asked, then the presentation time in milliseconds of the frame the
// image generator returns for it with zero tolerance, edit lists applied (or `error`).
import AVFoundation
import Foundation

let args = CommandLine.arguments
guard args.count >= 3 else {
    FileHandle.standardError.write("usage: avf_frames <file> <ms>...\n".data(using: .utf8)!)
    exit(2)
}
let asset = AVURLAsset(url: URL(fileURLWithPath: args[1]))
let generator = AVAssetImageGenerator(asset: asset)
generator.requestedTimeToleranceBefore = .zero
generator.requestedTimeToleranceAfter = .zero
generator.appliesPreferredTrackTransform = true
for a in args.dropFirst(2) {
    guard let ms = Int64(a) else { print("\(a) error"); continue }
    var actual = CMTime.zero
    do {
        _ = try generator.copyCGImage(at: CMTime(value: ms, timescale: 1000), actualTime: &actual)
        print("\(ms) \(String(format: "%.4f", actual.seconds * 1000.0))")
    } catch {
        print("\(ms) error")
    }
}
