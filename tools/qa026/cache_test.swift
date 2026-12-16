import Foundation
import CryptoKit

@main
struct CacheTest {
    static func main() throws {
        guard SecureEnclave.isAvailable else {
            print("No Secure Enclave on this runner. Hardware regression unavailable.")
            exit(77)
        }
        let dir = URL(fileURLWithPath: CommandLine.arguments[1])
        let key = dir.appendingPathComponent("wrapped")
        let box = dir.appendingPathComponent("cipher")
        let sample = Data("synthetic-fake-credential-026".utf8)
        let label = Data("test.openai.epoch1".utf8)
        if fixtureBuild == "A" {
            let (blob, ciphertext) = try DeviceCache.seal(sample, label)
            precondition(blob.range(of: sample) == nil && ciphertext.range(of: sample) == nil)
            try blob.write(to: key)
            try ciphertext.write(to: box)
            print("A sealed synthetic credential")
        } else {
            let blob = try Data(contentsOf: key)
            let ciphertext = try Data(contentsOf: box)
            let plain = try DeviceCache.open(blob, ciphertext, label)
            precondition(plain == sample)
            var edited = ciphertext
            edited[edited.count-1] ^= 1
            for (k, b, l) in [(blob, edited, label), (blob, Data(), label),
                              (blob, ciphertext, Data("test.openai.epoch2".utf8)),
                              (blob, ciphertext, Data("test.chatgpt.epoch1".utf8)),
                              (Data(), ciphertext, label)] {
                precondition((try? DeviceCache.open(k,b,l)) == nil)
            }
            let (replacement, _) = try DeviceCache.seal(sample, label)
            precondition((try? DeviceCache.open(replacement, ciphertext, label)) == nil)
            print("B opened A. Wrong account, rotation, tampering, truncation, deletion and key substitution rejected.")
        }
    }
}
