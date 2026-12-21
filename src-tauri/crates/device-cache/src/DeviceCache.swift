// SPDX-License-Identifier: Apache-2.0
import CryptoKit
import Foundation
import LocalAuthentication

enum DeviceCache {
    enum Failure: Error { case unavailable, invalid }
    private static func context() -> LAContext {
        let value = LAContext()
        value.interactionNotAllowed = true
        return value
    }
    private static func derived(_ key: SecureEnclave.P256.KeyAgreement.PrivateKey,
                                _ peer: P256.KeyAgreement.PublicKey, _ label: Data) throws -> SymmetricKey {
        let shared = try key.sharedSecretFromKeyAgreement(with: peer)
        return shared.hkdfDerivedSymmetricKey(using: SHA256.self,
                    salt: Data("CodeFactory/credential-cache/v1".utf8),
                    sharedInfo: label, outputByteCount: 32)
    }
    static func seal(_ plain: Data, _ label: Data) throws -> (Data, Data) {
        guard SecureEnclave.isAvailable, !plain.isEmpty, !label.isEmpty,
              let acl = SecAccessControlCreateWithFlags(nil, kSecAttrAccessibleWhenUnlockedThisDeviceOnly,
                                                        [.privateKeyUsage], nil) else { throw Failure.unavailable }
        let key = try SecureEnclave.P256.KeyAgreement.PrivateKey(accessControl: acl, authenticationContext: context())
        let peer = P256.KeyAgreement.PrivateKey().publicKey
        let box = try AES.GCM.seal(plain, using: derived(key, peer, label), authenticating: label)
        guard let bytes = box.combined else { throw Failure.invalid }
        return (key.dataRepresentation, peer.x963Representation + bytes)
    }
    static func open(_ blob: Data, _ sealed: Data, _ label: Data) throws -> Data {
        guard SecureEnclave.isAvailable, !blob.isEmpty, sealed.count > 65 + 28, !label.isEmpty
        else { throw Failure.invalid }
        let key = try SecureEnclave.P256.KeyAgreement.PrivateKey(dataRepresentation: blob, authenticationContext: context())
        let peer = try P256.KeyAgreement.PublicKey(x963Representation: sealed.prefix(65))
        return try AES.GCM.open(AES.GCM.SealedBox(combined: sealed.dropFirst(65)),
                                using: derived(key, peer, label), authenticating: label)
    }
}

// All buffers are owned by Rust. No secret-bearing errors, file paths, or process arguments.
@_cdecl("cf_device_cache")
public func deviceCache(_ label: UnsafePointer<UInt8>, _ labelLen: Int,
                        _ input: UnsafePointer<UInt8>, _ count: Int,
                        _ blob: UnsafeMutablePointer<UInt8>, _ blobLen: Int,
                        _ blobCapacity: Int, _ output: UnsafeMutablePointer<UInt8>,
                        _ capacity: Int, _ written: UnsafeMutablePointer<Int>) -> Int {
    autoreleasepool {
        do {
            let context = Data(bytes: label, count: labelLen)
            let value = Data(bytes: input, count: count)
            let result: Data
            var size = blobLen
            if blobLen == 0 {
                let (wrapped, encrypted) = try DeviceCache.seal(value, context)
                size = wrapped.count
                guard size <= blobCapacity else { return 0 }
                wrapped.copyBytes(to: blob, count: size)
                result = encrypted
            } else {
                guard blobLen <= blobCapacity else { return 0 }
                result = try DeviceCache.open(Data(bytes: blob, count: blobLen), value, context)
            }
            guard !result.isEmpty, result.count <= capacity else { return 0 }
            result.copyBytes(to: output, count: result.count)
            written.pointee = result.count
            return size
        } catch { return 0 }
    }
}


// Match the same User-domain keychain as keyring. Bind a cache entry to the
// current persistent reference and modification date without requesting data.
@_cdecl("cf_cache_binding")
public func cacheBinding(_ service: UnsafePointer<CChar>, _ account: UnsafePointer<CChar>,
                         _ out: UnsafeMutablePointer<UInt8>) -> Bool {
    autoreleasepool {
        var keychain: SecKeychain?
        guard SecKeychainCopyDomainDefault(.user, &keychain) == errSecSuccess,
              let keychain else { return false }
        let query: [CFString: Any] = [
            kSecClass: kSecClassGenericPassword, kSecAttrAccount: String(cString: account),
            kSecAttrService: String(cString: service), kSecMatchSearchList: [keychain],
            kSecReturnAttributes: true, kSecReturnPersistentRef: true,
            kSecUseAuthenticationUI: kSecUseAuthenticationUIFail
        ]
        var result: CFTypeRef?
        guard SecItemCopyMatching(query as CFDictionary, &result) == errSecSuccess,
              let attrs = result as? [CFString: Any],
              let identifier = attrs[kSecValuePersistentRef] as? Data, !identifier.isEmpty,
              let date = attrs[kSecAttrModificationDate] as? Date else { return false }
        var binding = identifier
        withUnsafeBytes(of: date.timeIntervalSince1970.bitPattern.bigEndian) { binding.append(contentsOf: $0) }
        Data(SHA256.hash(data: binding)).copyBytes(to: out, count: 32)
        return true
    }
}
