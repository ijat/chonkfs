// Probe: what each layer (DiskArbitration, the Finder sidebar's volume list, NSURL) knows about mounts.
// Usage: probe [PATH...]   (PATHs get NSURL volume resource values)
import CoreServices
import DiskArbitration
import Foundation

setvbuf(stdout, nil, _IOLBF, 0)

// 1. DiskArbitration: every disk it publishes, volume-only (network) disks included.
print("== DiskArbitration")
let session = DASessionCreate(kCFAllocatorDefault)!
let appeared: DADiskAppearedCallback = { disk, _ in
    guard let d = DADiskCopyDescription(disk) as? [String: Any] else { return }
    let keys = ["DAMediaBSDName", "DAVolumePath", "DAVolumeKind", "DAVolumeName", "DAVolumeNetwork",
                "DAVolumeMountable", "DADeviceInternal", "DAMediaRemovable", "DAMediaEjectable",
                "DADeviceProtocol", "DAMediaSize", "DAMediaContent", "DAMediaWhole", "DADeviceModel"]
    let parts = keys.compactMap { k in d[k].map { "\(k.dropFirst(2))=\($0)" } }
    // Skip system plumbing: only disks with a volume path outside /System, or no volume at all.
    if let p = d["DAVolumePath"] as? URL, p.path.hasPrefix("/System") || p.path == "/" { return }
    if d["DAVolumePath"] == nil, (d["DADeviceInternal"] as? Bool) == true { return }
    print("  " + parts.joined(separator: " "))
}
DARegisterDiskAppearedCallback(session, nil, appeared, nil)
DASessionScheduleWithRunLoop(session, CFRunLoopGetMain(), CFRunLoopMode.defaultMode.rawValue)
CFRunLoopRunInMode(.defaultMode, 3, false)
DASessionUnscheduleFromRunLoop(session, CFRunLoopGetMain(), CFRunLoopMode.defaultMode.rawValue)

// 2. The Finder sidebar's "Locations" source list (LSSharedFileList, deprecated but readable).
print("== FavoriteVolumes (sidebar Locations source)")
if let list = LSSharedFileListCreate(nil, kLSSharedFileListFavoriteVolumes.takeUnretainedValue(), nil)?
    .takeRetainedValue()
{
    var seed: UInt32 = 0
    let items = (LSSharedFileListCopySnapshot(list, &seed)?.takeRetainedValue() as? [LSSharedFileListItem]) ?? []
    for item in items {
        let name = LSSharedFileListItemCopyDisplayName(item).takeRetainedValue() as String
        let flags = UInt32(kLSSharedFileListNoUserInteraction | kLSSharedFileListDoNotMountVolumes)
        let url = LSSharedFileListItemCopyResolvedURL(item, flags, nil)?.takeRetainedValue() as URL?
        let hidden = LSSharedFileListItemCopyProperty(item, kLSSharedFileListItemHidden.takeUnretainedValue())?
            .takeRetainedValue()
        print("  \(name) url=\(url?.path ?? "-") hidden=\(hidden.map { "\($0)" } ?? "-")")
    }
} else {
    print("  (could not open the list)")
}

// 3. NSURL volume resource values for each PATH.
let keys: [URLResourceKey] = [.volumeIsLocalKey, .volumeIsInternalKey, .volumeIsRemovableKey, .volumeIsEjectableKey,
                              .volumeIsBrowsableKey, .volumeIsAutomountedKey, .volumeIsRootFileSystemKey,
                              .volumeNameKey, .volumeLocalizedFormatDescriptionKey, .volumeURLForRemountingKey,
                              .volumeTypeNameKey, .volumeSubtypeKey, .volumeMountFromLocationKey]
for path in CommandLine.arguments.dropFirst() {
    print("== NSURL \(path)")
    do {
        let vals = try URL(fileURLWithPath: path).resourceValues(forKeys: Set(keys))
        for (k, v) in vals.allValues.sorted(by: { $0.key.rawValue < $1.key.rawValue }) {
            print("  \(k.rawValue.replacingOccurrences(of: "NSURL", with: ""))=\(v)")
        }
    } catch {
        print("  error: \(error)")
    }
}
