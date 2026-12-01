import CherryMobileKit
import CryptoKit
import ImageIO
import PhotosUI
import SwiftUI
import UniformTypeIdentifiers

/// A photo or file picked to send with a message. It goes to the Mac when
/// the message is sent (`AppModel.upload`), and the message names it.
struct PickedAttachment: Identifiable, Equatable {
    let id = UUID()
    let name: String
    let data: Data
    /// A small copy of an image; nil for another kind of file.
    let thumbnail: UIImage?

    /// The longest side an image keeps: agents' models take images about
    /// this size, and a phone's 48-megapixel photo would take long to send.
    static let maxPixels: CGFloat = 2048
    /// The most attachments one message takes.
    static let maxCount = 10

    static func == (lhs: PickedAttachment, rhs: PickedAttachment) -> Bool {
        lhs.id == rhs.id
    }

    /// A picked photo as the Mac gets it: a JPEG, PNG, GIF or WebP as it
    /// is unless it is larger than `maxPixels`; anything else (an iPhone's
    /// HEIC) or larger as a JPEG, turned the way it was. Nil when it isn't
    /// an image.
    nonisolated static func image(_ data: Data, name: String) -> PickedAttachment? {
        guard let source = CGImageSourceCreateWithData(data as CFData, nil),
              let type = CGImageSourceGetType(source).flatMap({ UTType($0 as String) }),
              let properties = CGImageSourceCopyPropertiesAtIndex(source, 0, nil) as? [CFString: Any]
        else { return nil }
        let width = properties[kCGImagePropertyPixelWidth] as? CGFloat ?? 0
        let height = properties[kCGImagePropertyPixelHeight] as? CGFloat ?? 0
        let keptAsIs: [UTType] = [.jpeg, .png, .gif, .webP]
        let base = (name as NSString).deletingPathExtension.isEmpty ? "photo" : (name as NSString).deletingPathExtension
        var sent = data
        var sentName = (name as NSString).pathExtension.isEmpty
            ? "\(base).\(type.preferredFilenameExtension ?? "jpg")"
            : name
        if !keptAsIs.contains(type) || max(width, height) > maxPixels {
            guard let jpeg = jpeg(from: source, maxPixels: maxPixels) else { return nil }
            sent = jpeg
            sentName = base + ".jpg"
        }
        return PickedAttachment(name: sentName, data: sent, thumbnail: thumbnail(of: source))
    }

    /// A file as it is, with a thumbnail when it is an image.
    nonisolated static func file(_ data: Data, name: String) -> PickedAttachment {
        let thumbnail = CGImageSourceCreateWithData(data as CFData, nil).flatMap(Self.thumbnail(of:))
        return PickedAttachment(name: name, data: data, thumbnail: thumbnail)
    }

    private nonisolated static func jpeg(from source: CGImageSource, maxPixels: CGFloat) -> Data? {
        let options = [
            kCGImageSourceCreateThumbnailFromImageAlways: true,
            kCGImageSourceCreateThumbnailWithTransform: true,
            kCGImageSourceThumbnailMaxPixelSize: maxPixels,
        ] as CFDictionary
        guard let image = CGImageSourceCreateThumbnailAtIndex(source, 0, options) else { return nil }
        let jpeg = NSMutableData()
        guard let destination = CGImageDestinationCreateWithData(jpeg, UTType.jpeg.identifier as CFString, 1, nil) else { return nil }
        CGImageDestinationAddImage(destination, image, [kCGImageDestinationLossyCompressionQuality: 0.85] as CFDictionary)
        return CGImageDestinationFinalize(destination) ? jpeg as Data : nil
    }

    private nonisolated static func thumbnail(of source: CGImageSource) -> UIImage? {
        let options = [
            kCGImageSourceCreateThumbnailFromImageAlways: true,
            kCGImageSourceCreateThumbnailWithTransform: true,
            kCGImageSourceThumbnailMaxPixelSize: 200,
        ] as CFDictionary
        return CGImageSourceCreateThumbnailAtIndex(source, 0, options).map { UIImage(cgImage: $0) }
    }

    /// A picture for the demo and its screenshots (`-demoAttachment YES`).
    static func demo() -> PickedAttachment {
        let size = CGSize(width: 640, height: 420)
        let image = UIGraphicsImageRenderer(size: size).image { context in
            let colors = [UIColor.systemPink.cgColor, UIColor.systemOrange.cgColor] as CFArray
            if let gradient = CGGradient(colorsSpace: CGColorSpaceCreateDeviceRGB(), colors: colors, locations: [0, 1]) {
                context.cgContext.drawLinearGradient(gradient, start: .zero, end: CGPoint(x: size.width, y: size.height), options: [])
            }
        }
        return PickedAttachment(name: "screenshot.jpg", data: image.jpegData(compressionQuality: 0.8) ?? Data(), thumbnail: image)
    }
}

/// "+": photos from the library, or files.
struct AttachButton: View {
    @Binding var attachments: [PickedAttachment]
    var size: CGFloat = 34
    @State private var photos: [PhotosPickerItem] = []
    @State private var choosesFiles = false
    @State private var problem: String?

    var body: some View {
        Menu {
            PhotosPicker(
                selection: $photos,
                maxSelectionCount: max(PickedAttachment.maxCount - attachments.count, 1),
                matching: .images
            ) {
                Label("Photos", systemImage: "photo.on.rectangle")
            }
            Button("Files", systemImage: "folder") { choosesFiles = true }
        } label: {
            Image(systemName: "plus")
                .font(.system(size: 16, weight: .semibold))
                .frame(width: size, height: size)
                .background(.fill.tertiary, in: .circle)
                .contentShape(.circle)
        }
        .buttonStyle(.plain)
        .foregroundStyle(.secondary)
        .disabled(attachments.count >= PickedAttachment.maxCount)
        .accessibilityLabel("Attach")
        .accessibilityIdentifier("attach")
        .fileImporter(isPresented: $choosesFiles, allowedContentTypes: [.item], allowsMultipleSelection: true) { result in
            guard case .success(let urls) = result else { return }
            Task { await add(urls) }
        }
        .onChange(of: photos) {
            let items = photos
            guard !items.isEmpty else { return }
            photos = []
            Task { await add(items) }
        }
        .alert("Can't attach that", isPresented: Binding(get: { problem != nil }, set: { if !$0 { problem = nil } })) {
            Button("OK") { problem = nil }
        } message: {
            Text(problem ?? "")
        }
    }

    private func add(_ items: [PhotosPickerItem]) async {
        for item in items where attachments.count < PickedAttachment.maxCount {
            guard let data = try? await item.loadTransferable(type: Data.self) else { continue }
            // The library doesn't say a photo's name.
            let name = "photo-\(attachments.count + 1)"
            let picked = await Task.detached { PickedAttachment.image(data, name: name) }.value
            if let picked { attachments.append(picked) }
        }
    }

    private func add(_ urls: [URL]) async {
        for url in urls where attachments.count < PickedAttachment.maxCount {
            let accessing = url.startAccessingSecurityScopedResource()
            defer { if accessing { url.stopAccessingSecurityScopedResource() } }
            let size = (try? url.resourceValues(forKeys: [.fileSizeKey]).fileSize) ?? 0
            guard size <= Self.maxFileBytes else {
                problem = "\(url.lastPathComponent) is larger than 64 MB."
                continue
            }
            guard let data = try? Data(contentsOf: url) else {
                problem = "\(url.lastPathComponent) couldn't be read."
                continue
            }
            let name = url.lastPathComponent
            let picked = await Task.detached {
                PickedAttachment.image(data, name: name) ?? PickedAttachment.file(data, name: name)
            }.value
            attachments.append(picked)
        }
    }

    /// The Mac takes files up to this size (`cherry host upload`).
    static let maxFileBytes = 64 * 1024 * 1024
}

/// The attachments picked, in a row: an image's picture, a file's name,
/// each with ✕ that takes it out.
struct AttachmentStrip: View {
    @Binding var attachments: [PickedAttachment]

    var body: some View {
        ScrollView(.horizontal) {
            HStack(spacing: 8) {
                ForEach(attachments) { attachment in
                    AttachmentTile(attachment: attachment)
                        .overlay(alignment: .topTrailing) {
                            Button("Remove", systemImage: "xmark") {
                                attachments.removeAll { $0.id == attachment.id }
                            }
                            .labelStyle(.iconOnly)
                            .font(.caption2.weight(.bold))
                            .padding(5)
                            .background(.thinMaterial, in: .circle)
                            .buttonStyle(.plain)
                            .padding(4)
                            .accessibilityIdentifier("remove-attachment")
                        }
                        .accessibilityIdentifier("picked-attachment")
                }
            }
        }
        .scrollIndicators(.hidden)
    }
}

/// An attachment's picture, or its name on a tile.
struct AttachmentTile: View {
    let attachment: PickedAttachment
    var side: CGFloat = 64

    var body: some View {
        Group {
            if let thumbnail = attachment.thumbnail {
                Image(uiImage: thumbnail)
                    .resizable()
                    .scaledToFill()
            } else {
                VStack(spacing: 4) {
                    Image(systemName: "doc")
                        .font(.title3)
                    Text(attachment.name)
                        .font(.caption2)
                        .lineLimit(2)
                        .multilineTextAlignment(.center)
                }
                .padding(6)
                .foregroundStyle(.secondary)
                .frame(maxWidth: .infinity, maxHeight: .infinity)
                .background(.fill.tertiary)
            }
        }
        .frame(width: side, height: side)
        .clipShape(.rect(cornerRadius: 14))
    }
}

/// The files a message you sent named, as chips: their names on the Mac.
struct AttachedFiles: View {
    /// Their paths on the Mac (or names).
    let paths: [String]

    var body: some View {
        VStack(alignment: .trailing, spacing: 4) {
            ForEach(Array(paths.enumerated()), id: \.offset) { _, path in
                let name = (path as NSString).lastPathComponent
                Label(name, systemImage: Self.isImage(name) ? "photo" : "doc")
                    .font(.footnote)
                    .lineLimit(1)
                    .truncationMode(.middle)
                    .padding(.horizontal, 10)
                    .padding(.vertical, 6)
                    .background(Color.accentColor.opacity(0.10), in: Capsule())
            }
        }
        .accessibilityIdentifier("attached-files")
    }

    static func isImage(_ name: String) -> Bool {
        UTType(filenameExtension: (name as NSString).pathExtension)?.conforms(to: .image) ?? false
    }
}

/// A picture you sent, in the conversation above your message's text.
struct SentImage: View {
    let image: UIImage

    var body: some View {
        Image(uiImage: image)
            .resizable()
            .aspectRatio(image.size, contentMode: .fit)
            .frame(maxWidth: 240, maxHeight: 320, alignment: .trailing)
            .clipShape(.rect(cornerRadius: 16))
            .accessibilityIdentifier("sent-image")
    }
}

/// The pictures this phone sent, kept on the phone by the path the Mac kept
/// each at (every upload's path is new: `<uuid>/<name>`), so a message that
/// names one shows it. The Mac's copy is what the agent reads; a picture
/// another device sent, or one gone from here, shows as its chip. Kept in
/// the app's caches for as long as the Mac keeps uploads (7 days).
enum SentImages {
    /// The longest side a picture is shown at, in pixels.
    static let maxPixels: CGFloat = 720
    static let keptFor: TimeInterval = 7 * 24 * 60 * 60

    nonisolated(unsafe) private static let memory = NSCache<NSString, UIImage>()

    static var directory: URL {
        FileManager.default.urls(for: .cachesDirectory, in: .userDomainMask)[0]
            .appendingPathComponent("Sent Images", isDirectory: true)
    }

    /// Keeps `data` for `path`, when it is a picture.
    static func keep(_ data: Data, forMacPath path: String) {
        guard let image = image(data) else { return }
        try? FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        try? data.write(to: file(for: path), options: [.atomic, .completeFileProtectionUntilFirstUserAuthentication])
        memory.setObject(image, forKey: path as NSString)
    }

    /// The picture kept for `path`, if this phone sent it.
    static func image(atMacPath path: String) -> UIImage? {
        if let cached = memory.object(forKey: path as NSString) { return cached }
        guard let data = try? Data(contentsOf: file(for: path)), let image = image(data) else { return nil }
        memory.setObject(image, forKey: path as NSString)
        return image
    }

    /// `data` as a picture to show, at most `maxPixels` on its longest side;
    /// nil when it isn't one.
    static func image(_ data: Data) -> UIImage? {
        guard let source = CGImageSourceCreateWithData(data as CFData, nil) else { return nil }
        let options = [
            kCGImageSourceCreateThumbnailFromImageAlways: true,
            kCGImageSourceCreateThumbnailWithTransform: true,
            kCGImageSourceThumbnailMaxPixelSize: maxPixels,
        ] as CFDictionary
        return CGImageSourceCreateThumbnailAtIndex(source, 0, options).map { UIImage(cgImage: $0, scale: 3, orientation: .up) }
    }

    /// Removes the pictures kept longer than `keptFor`.
    static func prune(now: Date = .now) {
        let files = (try? FileManager.default.contentsOfDirectory(at: directory, includingPropertiesForKeys: [.contentModificationDateKey])) ?? []
        for file in files {
            let modified = (try? file.resourceValues(forKeys: [.contentModificationDateKey]).contentModificationDate) ?? now
            if now.timeIntervalSince(modified) > keptFor {
                try? FileManager.default.removeItem(at: file)
            }
        }
    }

    private static func file(for path: String) -> URL {
        let digest = SHA256.hash(data: Data(path.utf8)).map { String(format: "%02x", $0) }.joined()
        return directory.appendingPathComponent(digest)
    }
}
