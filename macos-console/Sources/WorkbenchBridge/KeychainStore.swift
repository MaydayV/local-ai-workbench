import Foundation
import Security

public enum KeychainError: Error, LocalizedError, Sendable {
    case unexpectedData
    case osStatus(OSStatus)

    public var errorDescription: String? {
        switch self {
        case .unexpectedData:
            return "Keychain item data is not valid UTF-8"
        case .osStatus(let status):
            if let msg = SecCopyErrorMessageString(status, nil) as String? {
                return "Keychain error (\(status)): \(msg)"
            }
            return "Keychain error (\(status))"
        }
    }
}

public struct KeychainStore: Sendable {
    public static let pinnedService = "local-ai-workbench"
    public static let pinnedAccount = "llm_api_key"
    public static let accessGroupEnvKey = "WORKBENCH_KEYCHAIN_GROUP"

    public let service: String
    public let account: String
    public let accessGroup: String?

    public static func configuredAccessGroup(
        environment: [String: String] = ProcessInfo.processInfo.environment
    ) -> String? {
        guard let raw = environment[accessGroupEnvKey]?.trimmingCharacters(in: .whitespacesAndNewlines),
              !raw.isEmpty else {
            return nil
        }
        return raw
    }

    public init(
        service: String = KeychainStore.pinnedService,
        account: String = KeychainStore.pinnedAccount,
        accessGroup: String? = KeychainStore.configuredAccessGroup()
    ) {
        self.service = service
        self.account = account
        let trimmed = accessGroup?.trimmingCharacters(in: .whitespacesAndNewlines)
        self.accessGroup = (trimmed?.isEmpty == false) ? trimmed : nil
    }

    private func baseQuery(dataProtectionGroup: String?) -> [CFString: Any] {
        var query: [CFString: Any] = [
            kSecClass: kSecClassGenericPassword,
            kSecAttrService: service,
            kSecAttrAccount: account
        ]
        if let group = dataProtectionGroup {
            query[kSecUseDataProtectionKeychain] = true
            query[kSecAttrAccessGroup] = group
        }
        return query
    }

    public func readAPIKey() throws -> String? {
        if let group = accessGroup {
            var dpQuery = baseQuery(dataProtectionGroup: group)
            dpQuery[kSecReturnData] = true
            dpQuery[kSecMatchLimit] = kSecMatchLimitOne
            var dpItem: CFTypeRef?
            let dpStatus = SecItemCopyMatching(dpQuery as CFDictionary, &dpItem)
            if dpStatus == errSecSuccess {
                guard let data = dpItem as? Data, let value = String(data: data, encoding: .utf8) else {
                    throw KeychainError.unexpectedData
                }
                return value
            }
            if dpStatus != errSecMissingEntitlement && dpStatus != errSecItemNotFound {
                throw KeychainError.osStatus(dpStatus)
            }
        }

        var query = baseQuery(dataProtectionGroup: nil)
        query[kSecReturnData] = true
        query[kSecMatchLimit] = kSecMatchLimitOne

        var item: CFTypeRef?
        let status = SecItemCopyMatching(query as CFDictionary, &item)
        if status == errSecItemNotFound {
            return nil
        }
        guard status == errSecSuccess else {
            throw KeychainError.osStatus(status)
        }
        guard let data = item as? Data, let value = String(data: data, encoding: .utf8) else {
            throw KeychainError.unexpectedData
        }
        return value
    }

    public func saveAPIKey(_ value: String) throws {
        guard let data = value.data(using: .utf8) else {
            throw KeychainError.unexpectedData
        }

        let attributesToUpdate: [CFString: Any] = [
            kSecValueData: data
        ]

        if let group = accessGroup {
            let dpBase = baseQuery(dataProtectionGroup: group)
            let dpUpdate = SecItemUpdate(dpBase as CFDictionary, attributesToUpdate as CFDictionary)
            if dpUpdate == errSecSuccess {
                return
            }
            if dpUpdate == errSecItemNotFound {
                var dpAdd = dpBase
                dpAdd[kSecValueData] = data
                dpAdd[kSecAttrAccessible] = kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly
                let dpAddStatus = SecItemAdd(dpAdd as CFDictionary, nil)
                if dpAddStatus == errSecSuccess {
                    return
                }
                if dpAddStatus != errSecMissingEntitlement {
                    throw KeychainError.osStatus(dpAddStatus)
                }
            } else if dpUpdate != errSecMissingEntitlement {
                throw KeychainError.osStatus(dpUpdate)
            }
        }

        let base = baseQuery(dataProtectionGroup: nil)
        let updateStatus = SecItemUpdate(base as CFDictionary, attributesToUpdate as CFDictionary)
        if updateStatus == errSecSuccess {
            return
        }
        if updateStatus != errSecItemNotFound {
            throw KeychainError.osStatus(updateStatus)
        }

        var addQuery = base
        addQuery[kSecValueData] = data
        addQuery[kSecAttrAccessible] = kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly
        let addStatus = SecItemAdd(addQuery as CFDictionary, nil)
        guard addStatus == errSecSuccess else {
            throw KeychainError.osStatus(addStatus)
        }
    }

    public func deleteAPIKey() throws {
        if let group = accessGroup {
            let dpQuery = baseQuery(dataProtectionGroup: group)
            let dpStatus = SecItemDelete(dpQuery as CFDictionary)
            if dpStatus != errSecSuccess && dpStatus != errSecItemNotFound && dpStatus != errSecMissingEntitlement {
                throw KeychainError.osStatus(dpStatus)
            }
        }

        let query = baseQuery(dataProtectionGroup: nil)
        let status = SecItemDelete(query as CFDictionary)
        if status == errSecSuccess || status == errSecItemNotFound {
            return
        }
        throw KeychainError.osStatus(status)
    }

    public func maskedDisplay() -> String {
        guard let key = (try? readAPIKey()), !key.isEmpty else {
            return "未配置"
        }
        return Self.maskSecret(key)
    }

    public static func maskSecret(_ raw: String) -> String {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return "未配置" }
        if trimmed.count <= 8 {
            return String(repeating: "•", count: trimmed.count)
        }
        let prefix = trimmed.prefix(4)
        let suffix = trimmed.suffix(4)
        return "\(prefix)••••\(suffix)"
    }
}
