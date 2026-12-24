// SPDX-License-Identifier: Apache-2.0
import Foundation
import CryptoKit

@main struct Probe {
    static func main() throws {
        // Test-only, process-local authenticated cipher. Never a device fallback.
        let key = SymmetricKey(size: .bits256)
        let fixture = Cipher(seal: { data, aad in
            (Data([1]), try AES.GCM.seal(data, using: key, authenticating: aad).combined!)
        }, open: { blob, bytes, aad in
            guard blob == Data([1]) else { throw Rejected.invalid }
            return try AES.GCM.open(AES.GCM.SealedBox(combined: bytes), using: key, authenticating: aad)
        })
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: false, attributes: [.posixPermissions: 0o700])
        defer { try? FileManager.default.removeItem(at: dir) }
        let target = Ticket(id:"tx", version:"2", build:"B", identity:"main", session:"s")
        let json = Data(#"{"id":"s","model":"m","draft":{"id":"s","text":"synthetic draft","anonymous":false,"modelId":"m","cwd":null},"input":{"text":"composer","attachments":[{"id":"a","name":"n","path":"fixture","sizeBytes":4}]},"scrollTop":45}"#.utf8)
        func denied(_ body: () throws -> Void) {
            do { try body(); fatalError("unexpected acceptance") } catch {}
        }
        let file = dir.appendingPathComponent("workspace-v2")
        let writer = try Workspace(dir, fixture)
        denied { try writer.save(json, target, now:100, legacy:true) }
        for replacement in ["\"anonymous\":true", "\"anonymous\":false,\"token\":1"] {
            let unsafe = String(decoding: json, as: UTF8.self).replacingOccurrences(of:"\"anonymous\":false", with:replacement)
            denied { try writer.save(Data(unsafe.utf8), target, now:100, legacy:false) }
        }
        try writer.save(json, target, now:100, legacy:false)
        denied { try writer.save(json, target, now:101, legacy:false) }
        let disk = try Data(contentsOf:file)
        precondition(disk.range(of:Data("synthetic draft".utf8)) == nil)
        let reader = try Workspace(dir, fixture)
        func read(_ ticket: Ticket, _ now:Int64 = 101, _ applied:Bool = true) throws -> Data {
            try reader.claim(ticket, applied:applied, runningVersion:"2", runningBuild:"B", now:now)
        }
        denied { _ = try read(target,101,false) }
        denied { _ = try read(target,99) }
        denied { _ = try read(target,86500) }
        for field in [\Ticket.id, \.build, \.version, \.identity, \.session] {
            var wrong = target; wrong[keyPath:field] = "other"
            denied { _ = try read(wrong) }
        }
        try FileManager.default.linkItem(at:file,to:dir.appendingPathComponent("alias"))
        denied { _ = try read(target) }
        try FileManager.default.removeItem(at:dir.appendingPathComponent("alias"))
        var damaged = disk; damaged[damaged.count/2] ^= 1
        try damaged.write(to:file)
        denied { _ = try read(target) }
        try disk.write(to:file)
        let recovered = try read(target)
        precondition(recovered == json)
        denied { _ = try read(target) }
        denied { try reader.finish(target, session:"wrong") }
        try reader.finish(target, session:"s")
        precondition(!FileManager.default.fileExists(atPath:file.path))
        denied { _ = try read(target) }
        print("W3 synthetic applied receipt, fields, isolation, integrity and ACK passed")
    }
}
