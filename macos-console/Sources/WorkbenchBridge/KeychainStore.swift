import Foundation
import Security

public enum KeychainError: Error, LocalizedError, Sendable {
    case unexpectedData
    case invalidValue(String)
    case osStatus(OSStatus)

    public var errorDescription: String? {
        switch self {
        case .unexpectedData:
            return "Keychain item data is not valid UTF-8"
        case .invalidValue(let detail):
            return detail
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

    public static let maxAPIKeyBytes = 4096

    /// Shared single-line key validator matching `assistant-core --api-key-stdin` and HTTP header rules (F10).
    public static func validateAPIKey(_ raw: String) throws -> String {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else {
            throw KeychainError.invalidValue("API Key 不能为空")
        }
        guard trimmed.utf8.count <= maxAPIKeyBytes else {
            throw KeychainError.invalidValue("API Key 长度超出安全上限（\(maxAPIKeyBytes) 字节）")
        }
        if trimmed.unicodeScalars.contains(where: { $0.value < 0x20 || $0.value == 0x7f }) {
            throw KeychainError.invalidValue("API Key 包含非法换行或控制字符，请粘贴单行密钥")
        }
        return trimmed
    }

    public func saveAPIKey(_ value: String) throws {
        let validated = try Self.validateAPIKey(value)
        guard let data = validated.data(using: .utf8) else {
            throw KeychainError.unexpectedData
        }

        let attributesToUpdate: [CFString: Any] = [
            kSecValueData: data
        ]

        if let group = accessGroup {
            let dpBase = baseQuery(dataProtectionGroup: group)
            let dpUpdate = SecItemUpdate(dpBase as CFDictionary, attributesToUpdate as CFDictionary)
            if dpUpdate == errSecSuccess {
                // F6: Prune stale default-keychain duplicate for the active slot; fail if cleanup errors.
                if account == KeychainStore.pinnedAccount {
                    let delSt = SecItemDelete(baseQuery(dataProtectionGroup: nil) as CFDictionary)
                    if delSt != errSecSuccess && delSt != errSecItemNotFound {
                        throw KeychainError.osStatus(delSt)
                    }
                }
                return
            }
            if dpUpdate == errSecItemNotFound {
                var dpAdd = dpBase
                dpAdd[kSecValueData] = data
                dpAdd[kSecAttrAccessible] = kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly
                let dpAddStatus = SecItemAdd(dpAdd as CFDictionary, nil)
                if dpAddStatus == errSecSuccess {
                    if account == KeychainStore.pinnedAccount {
                        let delSt = SecItemDelete(baseQuery(dataProtectionGroup: nil) as CFDictionary)
                        if delSt != errSecSuccess && delSt != errSecItemNotFound {
                            throw KeychainError.osStatus(delSt)
                        }
                    }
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

    /// Normalizes a strict base URL to its origin key (`scheme://host[:port]`, default ports omitted)
    /// while rejecting leading/trailing whitespace, userinfo, query, and fragment components (F3).
    public static func originKey(forBaseUrl raw: String) -> String? {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty,
              raw == trimmed,
              !trimmed.contains("?"),
              !trimmed.contains("#"),
              let components = URLComponents(string: trimmed),
              components.user == nil,
              components.password == nil,
              components.query == nil,
              components.fragment == nil,
              let schemeRaw = components.scheme?.lowercased(),
              schemeRaw == "http" || schemeRaw == "https",
              let hostRaw = components.host?.lowercased(),
              !hostRaw.isEmpty else {
            return nil
        }
        var host = hostRaw
        if host.hasPrefix("[") && host.hasSuffix("]") {
            host = String(host.dropFirst().dropLast())
        }
        while host.hasSuffix(".") {
            host.removeLast()
        }
        guard !host.isEmpty else { return nil }
        let hostFormatted = host.contains(":") ? "[\(host)]" : host
        let defaultPort = (schemeRaw == "https") ? 443 : 80
        let port = components.port ?? defaultPort
        if port == defaultPort {
            return "\(schemeRaw)://\(hostFormatted)"
        }
        return "\(schemeRaw)://\(hostFormatted):\(port)"
    }

    public static func originAccount(forBaseUrl raw: String, baseAccount: String = KeychainStore.pinnedAccount) -> String? {
        guard let origin = originKey(forBaseUrl: raw) else { return nil }
        return "\(baseAccount):\(origin)"
    }

    private func originScopedStore(forBaseUrl baseUrl: String) -> KeychainStore? {
        guard let scopedAccount = Self.originAccount(forBaseUrl: baseUrl, baseAccount: account) else {
            return nil
        }
        return KeychainStore(service: service, account: scopedAccount, accessGroup: accessGroup)
    }

    /// Reads the API key for `baseUrl`. Invalid URLs return `nil` without touching the active slot (F3).
    /// When `preferActive` is true (same origin as persisted config), the active slot is the SOLE truth (F7):
    /// if active is absent (e.g. deleted), it returns `nil` instead of resurrecting a stale origin cache.
    public func readAPIKey(forBaseUrl baseUrl: String, preferActive: Bool = false) throws -> String? {
        guard let scoped = originScopedStore(forBaseUrl: baseUrl) else {
            return nil
        }
        if preferActive {
            guard let activeKey = try readAPIKey(), !activeKey.isEmpty else {
                return nil
            }
            return activeKey
        }
        if let scopedKey = try scoped.readAPIKey(), !scopedKey.isEmpty {
            return scopedKey
        }
        return nil
    }

    public func saveAPIKey(_ value: String, forBaseUrl baseUrl: String, updateActive: Bool) throws {
        let validated = try Self.validateAPIKey(value)
        guard let scoped = originScopedStore(forBaseUrl: baseUrl) else {
            throw KeychainError.invalidValue("接口地址无效，无法存入 API Key")
        }
        // F7: Write active slot first when updating active so UI/origin cache never gets ahead of backend.
        if updateActive {
            try saveAPIKey(validated)
        }
        try scoped.saveAPIKey(validated)
    }

    public func deleteAPIKey(forBaseUrl baseUrl: String, deleteActive: Bool) throws {
        guard let scoped = originScopedStore(forBaseUrl: baseUrl) else {
            throw KeychainError.invalidValue("接口地址无效，无法清除 API Key")
        }
        if deleteActive {
            try deleteAPIKey()
        }
        try scoped.deleteAPIKey()
    }

    public func maskedDisplay(forBaseUrl baseUrl: String, preferActive: Bool) -> String {
        guard Self.originKey(forBaseUrl: baseUrl) != nil else {
            return "地址无效"
        }
        do {
            guard let key = try readAPIKey(forBaseUrl: baseUrl, preferActive: preferActive),
                  !key.isEmpty else {
                return "未配置"
            }
            return Self.maskSecret(key)
        } catch {
            return "钥匙串读取异常"
        }
    }

    /// Non-destructively archives the currently active `llm_api_key` into `baseUrl`'s origin slot
    /// before switching providers (F1/F7: always preserves external key rotations too).
    public func archiveActiveKey(forBaseUrl baseUrl: String) throws {
        guard let scoped = originScopedStore(forBaseUrl: baseUrl) else { return }
        if let activeKey = try readAPIKey(), !activeKey.isEmpty {
            try scoped.saveAPIKey(activeKey)
        }
    }

    /// Synchronizes per-origin Keychain slots with the backend's active `llm_api_key` slot AFTER
    /// `monitor_config.json` has been validated and persisted (F1/F3/F7).
    /// Pass `skipArchive: true` when the caller already archived `oldBaseUrl` before persisting config.
    @discardableResult
    public func activateAPIKey(
        fromBaseUrl oldBaseUrl: String,
        toBaseUrl newBaseUrl: String,
        pendingDraft: String?,
        skipArchive: Bool = false
    ) throws -> String {
        guard Self.originKey(forBaseUrl: newBaseUrl) != nil else {
            throw KeychainError.invalidValue("目标接口地址无效，无法切换 API Key")
        }
        let oldOrigin = Self.originKey(forBaseUrl: oldBaseUrl)
        let newOrigin = Self.originKey(forBaseUrl: newBaseUrl)
        let originChanged = (oldOrigin != newOrigin)

        if originChanged && !skipArchive {
            try archiveActiveKey(forBaseUrl: oldBaseUrl)
        }

        let rawDraft = pendingDraft?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        if !rawDraft.isEmpty {
            let validated = try Self.validateAPIKey(rawDraft)
            try saveAPIKey(validated, forBaseUrl: newBaseUrl, updateActive: true)
            return Self.maskSecret(validated)
        }

        if originChanged {
            if let targetKey = try readAPIKey(forBaseUrl: newBaseUrl, preferActive: false),
               !targetKey.isEmpty {
                try saveAPIKey(targetKey)
                return Self.maskSecret(targetKey)
            } else {
                try deleteAPIKey()
                return "未配置"
            }
        }

        return maskedDisplay(forBaseUrl: newBaseUrl, preferActive: true)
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
