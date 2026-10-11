import Foundation
import FSKit

final class ChonkItem: FSItem {
    let fileID: FSItem.Identifier
    let index: Int  // -1 = root directory
    let name: FSFileName
    let size: UInt64

    init(fileID: FSItem.Identifier, index: Int, name: FSFileName, size: UInt64) {
        self.fileID = fileID
        self.index = index
        self.name = name
        self.size = size
    }

    var isDir: Bool { index < 0 }
}

/// Read-only volume: a root directory holding the image's flat file list.
final class ChonkVolume: FSVolume, FSVolume.Handler, FSVolume.ReadWriteHandler {
    let image: OpaquePointer
    let mtime: timespec
    let root: ChonkItem
    let items: [ChonkItem]

    init(image: OpaquePointer, imageMTime: Date, volumeID: FSVolume.Identifier, name: FSFileName) {
        self.image = image
        let t = imageMTime.timeIntervalSince1970
        mtime = timespec(tv_sec: Int(t), tv_nsec: Int((t - t.rounded(.down)) * 1e9))
        root = ChonkItem(fileID: .rootDirectory, index: -1, name: FSFileName(string: "/"), size: 0)
        items = (0..<chonk_count(image)).map { i in
            var len = 0
            let p = chonk_entry_name(image, i, &len)!
            return ChonkItem(fileID: FSItem.Identifier(UInt64(i) + 3), index: i,
                             name: FSFileName(data: Data(bytes: p, count: len)),
                             size: chonk_entry_size(image, i))
        }
        super.init(volumeID: volumeID, volumeName: name)
    }

    deinit { chonk_close(image) }

    func attributes(_ it: ChonkItem) -> FSItem.Attributes {
        let a = FSItem.Attributes()
        a.type = it.isDir ? .directory : .file
        a.mode = it.isDir ? 0o755 : 0o444
        a.linkCount = it.isDir ? 2 : 1
        a.uid = getuid()
        a.gid = getgid()
        a.flags = 0
        a.size = it.isDir ? 64 : it.size
        a.allocSize = a.size
        a.fileID = it.fileID
        a.parentID = it.isDir ? .parentOfRoot : .rootDirectory
        a.modifyTime = mtime
        a.changeTime = mtime
        a.accessTime = mtime
        a.birthTime = mtime
        return a
    }

    func item(_ i: FSItem) -> ChonkItem { i as! ChonkItem }

    // MARK: PathConf
    var maximumLinkCount: Int { 1 }
    var maximumNameLength: Int { 255 }
    var restrictsOwnershipChanges: Bool { true }
    var truncatesLongNames: Bool { false }

    // MARK: Common
    var supportedVolumeCapabilities: FSVolume.SupportedCapabilities {
        let c = FSVolume.SupportedCapabilities()
        c.supportsPersistentObjectIDs = true
        c.supports64BitObjectIDs = true
        c.supportsFastStatFS = true
        c.supports2TBFiles = true
        c.caseFormat = .insensitiveCasePreserving
        return c
    }

    var volumeStatistics: FSStatFSResult {
        let s = FSStatFSResult(fileSystemTypeName: "chonk")
        let used = items.reduce(UInt64(0)) { $0 + $1.size }
        s.blockSize = 4096
        s.ioSize = 1 << 20
        s.totalBytes = used
        s.usedBytes = used
        s.freeBytes = 0
        s.availableBytes = 0
        s.totalBlocks = (used + 4095) / 4096
        s.usedBlocks = s.totalBlocks
        s.totalFiles = UInt64(items.count) + 1
        return s
    }

    var requestedMountOptions: FSVolume.MountOptions { .readOnly }

    func activateVolume(options: FSTaskOptions, replyHandler reply: @escaping (FSActivateResult?, (any Error)?) -> Void) {
        reply(FSActivateResult(rootItem: root), nil)
    }

    func deactivateVolume(options: FSDeactivateOptions, replyHandler reply: @escaping ((any Error)?) -> Void) { reply(nil) }
    func mount(options: FSTaskOptions, replyHandler reply: @escaping ((any Error)?) -> Void) { reply(nil) }
    func unmount(replyHandler reply: @escaping () -> Void) { reply() }
    func synchronize(flags: FSSyncFlags, replyHandler reply: @escaping ((any Error)?) -> Void) { reply(nil) }
    func reclaimItem(_ item: FSItem, replyHandler reply: @escaping ((any Error)?) -> Void) { reply(nil) }

    // MARK: Lookup / attributes / enumerate
    func lookupItem(named name: FSFileName, in directory: FSItem, context: FSContext,
                    replyHandler reply: @escaping (FSLookupItemResult?, (any Error)?) -> Void) {
        guard item(directory).isDir,
              let it = items.first(where: { $0.name.data == name.data })
                ?? items.first(where: { name.string != nil && $0.name.string?.caseInsensitiveCompare(name.string!) == .orderedSame })
        else { reply(nil, fs_errorForPOSIXError(ENOENT)); return }
        reply(FSLookupItemResult(foundItem: it, itemName: it.name, itemAttributes: attributes(it)), nil)
    }

    func getAttributes(_ desired: FSItem.GetAttributesRequest, of it: FSItem, context: FSContext,
                       replyHandler reply: @escaping (FSGetAttributesResult?, (any Error)?) -> Void) {
        reply(FSGetAttributesResult(attributes: attributes(item(it))), nil)
    }

    func setAttributes(_ new: FSItem.SetAttributesRequest, on it: FSItem, context: FSContext,
                       replyHandler reply: @escaping (FSSetAttributesResult?, (any Error)?) -> Void) {
        reply(nil, fs_errorForPOSIXError(EROFS))
    }

    func enumerateDirectory(_ directory: FSItem, startingAt cookie: FSDirectoryCookie, verifier: FSDirectoryVerifier,
                            attributes wanted: FSItem.GetAttributesRequest?, packer: FSDirectoryEntryPacker, context: FSContext,
                            replyHandler reply: @escaping (FSEnumerateDirectoryResult?, (any Error)?) -> Void) {
        let v = FSDirectoryVerifier(rawValue: 1)
        guard item(directory).isDir else { reply(nil, fs_errorForPOSIXError(ENOTDIR)); return }
        // Cookie n = next entry index in [".", "..", items...]; "." and ".." only for plain readdir.
        var entries: [(FSFileName, ChonkItem)] = []
        if wanted == nil {
            entries.append((FSFileName(string: "."), root))
            entries.append((FSFileName(string: ".."), root))
        }
        entries += items.map { ($0.name, $0) }
        var n = Int(cookie.rawValue)
        while n < entries.count {
            let (name, it) = entries[n]
            let ok = packer.packEntry(name: name, itemType: it.isDir ? .directory : .file,
                                      itemID: name.string == ".." ? .parentOfRoot : it.fileID,
                                      nextCookie: FSDirectoryCookie(rawValue: UInt64(n + 1)),
                                      attributes: wanted == nil ? nil : attributes(it))
            if !ok { break }
            n += 1
        }
        reply(FSEnumerateDirectoryResult(verifier: v.rawValue), nil)
    }

    func readSymbolicLink(_ it: FSItem, context: FSContext,
                          replyHandler reply: @escaping (FSReadSymlinkResult?, (any Error)?) -> Void) {
        reply(nil, fs_errorForPOSIXError(EINVAL))
    }

    // MARK: Read / write
    func read(from it: FSItem, at offset: off_t, length: Int, into buffer: FSMutableFileDataBuffer,
              replyHandler reply: @escaping (FSReadFileResult?, (any Error)?) -> Void) {
        let ci = item(it)
        guard !ci.isDir else { reply(nil, fs_errorForPOSIXError(EISDIR)); return }
        let n = buffer.withUnsafeMutableBytes { p in
            chonk_read(image, ci.index, UInt64(offset), p.baseAddress!.assumingMemoryBound(to: UInt8.self), min(length, p.count))
        }
        if n < 0 { reply(nil, fs_errorForPOSIXError(Int32(-n))); return }
        reply(FSReadFileResult(bytesRead: n, itemAttributes: attributes(ci)), nil)
    }

    func write(contents: Data, to it: FSItem, at offset: off_t,
               replyHandler reply: @escaping (FSWriteFileResult?, (any Error)?) -> Void) {
        reply(nil, fs_errorForPOSIXError(EROFS))
    }

    // MARK: Mutations (read-only spike)
    func createItem(named name: FSFileName, type: FSItem.ItemType, in directory: FSItem, attributes: FSItem.SetAttributesRequest,
                    context: FSContext, replyHandler reply: @escaping (FSCreateItemResult?, (any Error)?) -> Void) {
        reply(nil, fs_errorForPOSIXError(EROFS))
    }

    func createSymbolicLink(named name: FSFileName, in directory: FSItem, attributes: FSItem.SetAttributesRequest,
                            linkContents: FSFileName, context: FSContext,
                            replyHandler reply: @escaping (FSCreateSymlinkResult?, (any Error)?) -> Void) {
        reply(nil, fs_errorForPOSIXError(EROFS))
    }

    func createLink(to it: FSItem, named name: FSFileName, in directory: FSItem, context: FSContext,
                    replyHandler reply: @escaping (FSCreateLinkResult?, (any Error)?) -> Void) {
        reply(nil, fs_errorForPOSIXError(EROFS))
    }

    func renameItem(_ it: FSItem, inDirectory src: FSItem, named srcName: FSFileName, to dstName: FSFileName,
                    inDirectory dst: FSItem, overItem: FSItem?, context: FSContext,
                    replyHandler reply: @escaping (FSRenameItemResult?, (any Error)?) -> Void) {
        reply(nil, fs_errorForPOSIXError(EROFS))
    }

    func removeItem(_ it: FSItem, named name: FSFileName, from directory: FSItem, context: FSContext,
                    replyHandler reply: @escaping (FSRemoveItemResult?, (any Error)?) -> Void) {
        reply(nil, fs_errorForPOSIXError(EROFS))
    }
}
