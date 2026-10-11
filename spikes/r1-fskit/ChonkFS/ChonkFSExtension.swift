import ExtensionFoundation
import Foundation
import FSKit

@main
struct ChonkFSExtension: UnaryFileSystemExtension {
    var fileSystem: FSUnaryFileSystem & FSUnaryFileSystemOperations {
        ChonkFileSystem()
    }
}
