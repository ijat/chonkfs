import CryptoKit
import Foundation
import FSKit
import os

let log = Logger(subsystem: "my.ijat.chonk.spike.fs", category: "fs")

/// Stable container/volume UUID derived from the image path, so probe and load agree.
func stableUUID(for url: URL) -> UUID {
    let d = Array(Insecure.MD5.hash(data: Data(url.standardizedFileURL.path.utf8)))
    return UUID(uuid: (d[0], d[1], d[2], d[3], d[4], d[5], d[6], d[7],
                       d[8], d[9], d[10], d[11], d[12], d[13], d[14], d[15]))
}

/// Opens the image inside the resource's security scope.
func withScopedPath<T>(_ r: FSPathURLResource, _ body: (String) -> T) -> T {
    let scoped = r.url.startAccessingSecurityScopedResource()
    defer { if scoped { r.url.stopAccessingSecurityScopedResource() } }
    return body(r.url.path)
}

final class ChonkFileSystem: FSUnaryFileSystem, FSUnaryFileSystemOperations {
    func probeResource(resource: FSResource, replyHandler: @escaping (FSProbeResult?, (any Error)?) -> Void) {
        guard let r = resource as? FSPathURLResource else {
            log.error("probe: not a path resource: \(String(describing: type(of: resource)))")
            replyHandler(.notRecognized, nil)
            return
        }
        let ok = withScopedPath(r) { path -> Bool in
            guard let h = chonk_open(path) else { return false }
            chonk_close(h)
            return true
        }
        log.info("probe \(r.url.path, privacy: .public): \(ok)")
        guard ok else { replyHandler(.notRecognized, nil); return }
        let name = r.url.deletingPathExtension().lastPathComponent
        replyHandler(.usable(name: name, containerID: FSContainerIdentifier(uuid: stableUUID(for: r.url))), nil)
    }

    func loadResource(resource: FSResource, options: FSTaskOptions, replyHandler: @escaping (FSVolume?, (any Error)?) -> Void) {
        guard let r = resource as? FSPathURLResource else {
            replyHandler(nil, fs_errorForPOSIXError(EINVAL))
            return
        }
        // Keep the security scope open for the volume's lifetime; the image fd is opened now.
        _ = r.url.startAccessingSecurityScopedResource()
        guard let h = chonk_open(r.url.path) else {
            log.error("load: chonk_open failed for \(r.url.path, privacy: .public)")
            replyHandler(nil, fs_errorForPOSIXError(EIO))
            return
        }
        let mtime = (try? FileManager.default.attributesOfItem(atPath: r.url.path)[.modificationDate] as? Date) ?? Date()
        let volume = ChonkVolume(image: h, imageMTime: mtime,
                                 volumeID: FSVolume.Identifier(uuid: stableUUID(for: r.url)),
                                 name: FSFileName(string: r.url.deletingPathExtension().lastPathComponent))
        containerStatus = .ready
        log.info("load ok: \(chonk_count(h)) entries")
        replyHandler(volume, nil)
    }

    func unloadResource(resource: FSResource, options: FSTaskOptions) async throws {
        if let r = resource as? FSPathURLResource { r.url.stopAccessingSecurityScopedResource() }
    }
}
