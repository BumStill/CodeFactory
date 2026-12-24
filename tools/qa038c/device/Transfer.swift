// SPDX-License-Identifier: Apache-2.0
import Foundation

@main struct Transfer {
    static func main() throws {
        let dir = URL(fileURLWithPath: FileManager.default.currentDirectoryPath, isDirectory: true)
        let slot = dir.appendingPathComponent("workspace-v2")
        let store = try Workspace(dir, Cipher.device)
        let ticket = Ticket(id:"fixture-receipt", version:"2.0.0", build:"build-b", identity:"com.codefactory.qa038c.transfer", session:"fixture-session")
        let snapshot = Data(#"{"id":"fixture-session","model":"fixture","draft":{"id":"fixture-session","modelId":"fixture","cwd":null,"anonymous":false,"text":"draft data"},"input":{"text":"pending input","attachments":[{"id":"att","name":"demo.txt","path":"fixture/demo.txt","sizeBytes":42}]},"scrollTop":123.5}"#.utf8)
        let now = Int64(Date().timeIntervalSince1970)
        #if WRITER_A
        try store.save(snapshot,ticket,now:now,legacy:false)
        print("A: sealed and read back")
        #elseif WRITER_B
        let original = try Data(contentsOf:slot)
        func claim(_ receipt: Ticket, state: String = "applied", version: String = "2.0.0", build: String = "build-b") throws -> Data {
            try store.claim(receipt, applied:state == "applied", runningVersion:version, runningBuild:build, now:now)
        }
        func reject(_ expected: Data, _ attempt: () throws -> Data) throws {
            do { _ = try attempt() } catch {
                guard try Data(contentsOf:slot) == expected else { throw Rejected.invalid }
                return
            }
            throw Rejected.invalid
        }
        try reject(original) { try claim(ticket,state:"still_unknown") }
        try reject(original) { try claim(ticket,version:"1.0.0") }
        try reject(original) { try claim(ticket,build:"build-a") }
        for field in [\Ticket.id, \.version, \.build, \.session, \.identity] {
            var wrong = ticket
            wrong[keyPath:field] = "mismatch"
            try reject(original) { try claim(wrong,version:wrong.version,build:wrong.build) }
        }
        // Change the final authenticated byte, not the envelope syntax or peer key.
        guard var box = try JSONSerialization.jsonObject(with:original) as? [String:Any],
              let text = box["cipher"] as? String, var cipher = Data(base64Encoded:text), cipher.count > 93 else { throw Rejected.invalid }
        cipher[cipher.count-1] ^= 1
        box["cipher"] = cipher.base64EncodedString()
        let damaged = try JSONSerialization.data(withJSONObject:box)
        try damaged.write(to:slot)
        try reject(damaged) { try claim(ticket) }
        try original.write(to:slot)
        guard try claim(ticket) == snapshot else { throw Rejected.invalid }
        try store.finish(ticket,session:ticket.session)
        guard !(try FileManager.default.contentsOfDirectory(atPath:dir.path)).contains(slot.lastPathComponent) else { throw Rejected.invalid }
        if (try? claim(ticket)) != nil { throw Rejected.invalid }
        print("B: negatives preserved slot; applied recovery matched; ACK removed slot")
        #else
        #error("Compile with a fixture role")
        #endif
    }
}
