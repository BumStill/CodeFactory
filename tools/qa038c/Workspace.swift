// SPDX-License-Identifier: Apache-2.0
import Foundation
import Darwin

enum Rejected: Error { case invalid }
struct Cipher {
    let seal: (Data, Data) throws -> (Data, Data)
    let open: (Data, Data, Data) throws -> Data
    static let device = Cipher(seal: DeviceCache.seal, open: DeviceCache.open)
}
// Supplied by trusted updater state, never deserialized from the checkpoint.
struct Ticket: Equatable {
    var id, version, build, identity, session: String
    func label(_ saved: Int64) throws -> Data {
        let fields = [id, version, build, identity, session]
        guard fields.allSatisfy({ !$0.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty && $0.utf8.count <= 512 }) else { throw Rejected.invalid }
        return try JSONEncoder().encode(["CodeFactory/update-workspace/v2", String(saved)] + fields)
    }
}
private struct Box: Codable { let saved: Int64; let wrapped, cipher: Data }
private struct Payload: Codable {
    struct Draft: Codable {
        let id, modelId, text: String
        let cwd, firstMessageId: String?
        let anonymous: Bool
        enum Mode: String, Codable { case safe, standard, trusted }
        let permissionMode: Mode?
    }
    struct Input: Codable {
        struct Attachment: Codable { let id, name, path: String; let sizeBytes: UInt64 }
        let text: String; let attachments: [Attachment]; let secret, uploading: Bool?
    }
    let id, model: String; let draft: Draft?; let input: Input?; let scrollTop: Double?
    static func check(_ data: Data, _ ticket: Ticket) throws {
        guard data.count <= 1_048_576 else { throw Rejected.invalid }
        let value = try JSONDecoder().decode(Self.self, from: data)
        guard value.id == ticket.session, !value.model.isEmpty,
              value.draft.map({ !$0.anonymous && $0.id == value.id }) ?? true,
              value.input?.secret != true, value.input?.uploading != true,
              (value.input?.attachments.count ?? 0) <= 128,
              var original = try JSONSerialization.jsonObject(with:data) as? [String:Any],
              let allowed = try JSONSerialization.jsonObject(with:JSONEncoder().encode(value)) as? NSDictionary else { throw Rejected.invalid }
        if original["draft"] is NSNull { original.removeValue(forKey:"draft") }
        if var draft = original["draft"] as? [String:Any], draft["cwd"] is NSNull {
            draft.removeValue(forKey:"cwd"); original["draft"] = draft
        }
        guard allowed.isEqual(to:original) else { throw Rejected.invalid }
    }
}

// Isolated, single-slot prototype. The caller owns the private directory.
final class Workspace {
    private let root: Int32, cipher: Cipher
    private let slot = "workspace-v2"
    private let lock = NSLock()
    private var held: (Ticket, Data)?
    init(_ dir: URL, _ cipher: Cipher = .device) throws {
        let fd = open(dir.path, O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)
        guard fd >= 0 else { throw Rejected.invalid }
        root = fd; self.cipher = cipher
    }
    deinit { close(root) }
    private func check(_ fd: Int32, directory: Bool = false) throws -> Int {
        var s = stat()
        guard fstat(fd, &s) == 0, s.st_uid == geteuid(),
              s.st_mode == (directory ? 0o40700 : 0o100600),
              directory || (s.st_nlink == 1 && s.st_size <= 2_100_000) else { throw Rejected.invalid }
        errno = 0
        if let acl = acl_get_fd(fd) {
            defer { acl_free(UnsafeMutableRawPointer(acl)) }
            var entry: acl_entry_t?
            errno = 0
            guard acl_get_entry(acl, Int32(ACL_FIRST_ENTRY.rawValue), &entry) == -1, errno == EINVAL else { throw Rejected.invalid }
        } else if errno != ENOENT { throw Rejected.invalid }
        return Int(s.st_size)
    }
    private func acquire() throws {
        _ = try check(root, directory:true)
        guard held == nil, flock(root, LOCK_EX | LOCK_NB) == 0 else { throw Rejected.invalid }
    }
    private func readSlot(_ name: String) throws -> Data {
        let fd = openat(root, name, O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC)
        guard fd >= 0 else { throw Rejected.invalid }
        let file = FileHandle(fileDescriptor:fd, closeOnDealloc:true)
        defer { try? file.close() }
        let count = try check(fd)
        guard count > 0, let bytes = try file.read(upToCount:count+1), bytes.count == count else { throw Rejected.invalid }
        return bytes
    }
    func save(_ data: Data, _ ticket: Ticket, now: Int64, legacy: Bool) throws {
        lock.lock(); defer { lock.unlock() }
        guard !legacy, now > 0 else { throw Rejected.invalid }
        try Payload.check(data,ticket)
        try acquire(); defer { flock(root, LOCK_UN) }
        let aad = try ticket.label(now)
        let (wrapped, sealed) = try cipher.seal(data,aad)
        let bytes = try JSONEncoder().encode(Box(saved:now, wrapped:wrapped, cipher:sealed))
        let temp = UUID().uuidString
        let fd = openat(root,temp,O_CREAT | O_WRONLY | O_EXCL | O_CLOEXEC | O_NOFOLLOW,0o600)
        guard fd >= 0 else { throw Rejected.invalid }
        defer { unlinkat(root,temp,0) }
        let file = FileHandle(fileDescriptor:fd, closeOnDealloc:true)
        _ = try check(fd)
        try file.write(contentsOf:bytes); try file.synchronize(); try file.close()
        let box = try JSONDecoder().decode(Box.self,from:readSlot(temp))
        guard box.saved == now, try cipher.open(box.wrapped,box.cipher,aad) == data,
              renameatx_np(root,temp,root,slot,UInt32(RENAME_EXCL)) == 0, fsync(root) == 0 else { throw Rejected.invalid }
    }
    func claim(_ ticket: Ticket, applied: Bool, runningVersion: String, runningBuild: String, now: Int64) throws -> Data {
        lock.lock(); defer { lock.unlock() }
        guard applied, runningVersion == ticket.version, runningBuild == ticket.build else { throw Rejected.invalid }
        try acquire(); defer { if held == nil { flock(root, LOCK_UN) } }
        let raw = try readSlot(slot)
        let box = try JSONDecoder().decode(Box.self,from:raw)
        guard box.saved > 0, now >= box.saved, now - box.saved < 86400 else { throw Rejected.invalid }
        let data = try cipher.open(box.wrapped,box.cipher,ticket.label(box.saved))
        try Payload.check(data,ticket)
        held = (ticket,raw)
        return data
    }
    func finish(_ ticket: Ticket, session: String) throws {
        lock.lock(); defer { lock.unlock() }
        guard let (owner,raw) = held, ticket == owner, session == owner.session,
              try readSlot(slot) == raw, unlinkat(root,slot,0) == 0 else { throw Rejected.invalid }
        held = nil; flock(root, LOCK_UN)
        guard fsync(root) == 0 else { throw Rejected.invalid }
    }
}
