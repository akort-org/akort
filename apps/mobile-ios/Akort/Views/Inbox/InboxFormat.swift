import Foundation

internal enum InboxFormat {
    static func render(_ template: String, _ values: [String: String]) -> String {
        var result = template
        for (key, value) in values {
            result = result.replacingOccurrences(of: "{\(key)}", with: value)
        }
        return result
    }

    static func clampFraction(_ value: Double) -> Double {
        guard value.isFinite else { return 0.0 }
        return min(max(value, 0.0), 1.0)
    }

    static func percentString(_ fraction: Double) -> String {
        let pct = Int((clampFraction(fraction) * 100.0).rounded())
        return "\(pct)%"
    }

    static func remainingPercent(_ usedFraction: Double) -> Int {
        Int(((1.0 - clampFraction(usedFraction)) * 100.0).rounded())
    }

    static func formatMicros(_ micros: UInt64) -> String {
        let cents = (micros + 5_000) / 10_000
        let dollars = cents / 100
        let remainder = cents % 100
        let padded = remainder < 10 ? "0\(remainder)" : "\(remainder)"
        return "$\(dollars).\(padded)"
    }

    static func formatSignedMicros(_ micros: Int64) -> String {
        let isNegative = micros < 0
        let magnitude = micros == Int64.min ? UInt64(Int64.max) + 1 : UInt64(abs(micros))
        let formatted = formatMicros(magnitude)
        if isNegative {
            return "-\(formatted)"
        }
        return micros > 0 ? "+\(formatted)" : formatted
    }

    static func formatBytes(_ bytes: UInt64) -> String {
        let kb: UInt64 = 1_024
        let mb: UInt64 = 1_024 * 1_024
        if bytes >= mb {
            let tenths = (bytes * 10) / mb
            return "\(tenths / 10).\(tenths % 10) MB"
        }
        if bytes >= kb {
            let whole = bytes / kb
            return "\(whole) KB"
        }
        return "\(bytes) B"
    }

    static func formatTenths(_ tenths: UInt16) -> String {
        "\(tenths / 10).\(tenths % 10)"
    }

    static func formatPercentDouble(_ value: Double) -> String {
        guard value.isFinite else { return "0.0%" }
        let tenths = Int((value * 10.0).rounded())
        let sign = tenths < 0 ? "-" : ""
        let mag = abs(tenths)
        return "\(sign)\(mag / 10).\(mag % 10)%"
    }

    static func formatTimestampMs(_ ms: Int64) -> String {
        let date = Date(timeIntervalSince1970: TimeInterval(ms) / 1000.0)
        return date.formatted(date: .abbreviated, time: .shortened)
    }

    static func formatTokenCount(_ tokens: UInt64) -> String {
        if tokens >= 1_000_000 {
            let tenths = (tokens * 10) / 1_000_000
            return "\(tenths / 10).\(tenths % 10)M"
        }
        if tokens >= 1_000 {
            let tenths = (tokens * 10) / 1_000
            return "\(tenths / 10).\(tenths % 10)k"
        }
        return "\(tokens)"
    }

    static func localizedKind(_ kind: NeedsYouKind) -> String {
        switch kind {
        case .modelApproval:
            return String(localized: "inbox.kind.model_approval", table: "Inbox")
        case .browserOrigin:
            return String(localized: "inbox.kind.browser_origin", table: "Inbox")
        case .decision:
            return String(localized: "inbox.kind.decision", table: "Inbox")
        case .approval:
            return String(localized: "inbox.kind.approval", table: "Inbox")
        case .escalation:
            return String(localized: "inbox.kind.escalation", table: "Inbox")
        case .grant:
            return String(localized: "inbox.kind.grant", table: "Inbox")
        case .failedCi:
            return String(localized: "inbox.kind.failed_ci", table: "Inbox")
        case .other:
            return String(localized: "inbox.kind.other", table: "Inbox")
        case .actionPrompt:
            return String(localized: "inbox.kind.action_prompt", table: "Inbox")
        }
    }

    static func localizedAttachment(_ attachment: BrowserTabAttachment) -> String {
        switch attachment {
        case .akortTabGroup:
            return String(localized: "inbox.browser.attachment_akort_group", table: "Inbox")
        case .userAttached:
            return String(localized: "inbox.browser.attachment_user_attached", table: "Inbox")
        }
    }

    static func localizedOriginApproval(_ status: ExternalOriginApproval) -> String {
        switch status {
        case .notRequired:
            return String(localized: "inbox.browser.status_not_required", table: "Inbox")
        case .pending:
            return String(localized: "inbox.browser.status_pending", table: "Inbox")
        case .approved:
            return String(localized: "inbox.browser.status_approved", table: "Inbox")
        case .denied:
            return String(localized: "inbox.browser.status_denied", table: "Inbox")
        }
    }

    static func localizedDesignGateState(_ state: DesignGateState) -> String {
        switch state {
        case .pending:
            return String(localized: "inbox.design_gate.state_pending", table: "Inbox")
        case .approved:
            return String(localized: "inbox.design_gate.state_approved", table: "Inbox")
        case .revise:
            return String(localized: "inbox.design_gate.state_revise", table: "Inbox")
        case .waived:
            return String(localized: "inbox.design_gate.state_waived", table: "Inbox")
        }
    }

    static func localizedGranteeKind(_ kind: ThreadReadGranteeKind) -> String {
        switch kind {
        case .principal:
            return String(localized: "inbox.grant.kind_principal", table: "Inbox")
        case .agent:
            return String(localized: "inbox.grant.kind_agent", table: "Inbox")
        }
    }

    static func localizedAccountSourceKind(_ kind: AccountSourceKind) -> String {
        switch kind {
        case .local:
            return String(localized: "accounts.source_kind.local", table: "Inbox")
        case .cliProxy:
            return String(localized: "accounts.source_kind.cli_proxy", table: "Inbox")
        case .custom:
            return String(localized: "accounts.source_kind.custom", table: "Inbox")
        }
    }

    static func localizedRefreshOwner(_ owner: AccountRefreshOwner) -> String {
        switch owner {
        case .localHarness:
            return String(localized: "accounts.refresh_owner.local_harness", table: "Inbox")
        case .cliProxy:
            return String(localized: "accounts.refresh_owner.cli_proxy", table: "Inbox")
        case .none:
            return String(localized: "accounts.refresh_owner.none", table: "Inbox")
        }
    }

    static func localizedRouteMode(_ mode: RouteMode) -> String {
        switch mode {
        case .direct:
            return String(localized: "settings.connect.mode_direct", table: "Inbox")
        case .coordination:
            return String(localized: "settings.connect.mode_relay", table: "Inbox")
        case .directPublic:
            return String(localized: "settings.connect.mode_tunnel", table: "Inbox")
        }
    }

    static func localizedRouteKind(_ kind: RouteKind) -> String {
        switch kind {
        case .directTls:
            return String(localized: "settings.connect.hop_direct_tls", table: "Inbox")
        case .meshNoise:
            return String(localized: "settings.connect.hop_mesh_noise", table: "Inbox")
        case .coord:
            return String(localized: "settings.connect.hop_coord", table: "Inbox")
        }
    }

    static func retiredIntentsSummary(_ host: PairedHostRecord) -> String {
        if host.retiredIntentsUnreadable {
            return render(
                String(localized: "inbox.outbox.retired_intents_unreadable", table: "Inbox"),
                ["host": host.envId]
            )
        }
        return render(
            String(localized: "inbox.outbox.retired_intents_summary", table: "Inbox"),
            ["host": host.envId, "count": "\(host.retiredIntentCount)"]
        )
    }

    static func localizedHostStatus(_ status: HostStatus) -> String {
        switch status {
        case .ready:
            return String(localized: "settings.host.status_ready", table: "Inbox")
        case .reconfirmRequired:
            return String(localized: "settings.host.status_reconfirm", table: "Inbox")
        }
    }

    static func localizedDocKind(_ kind: DocKind) -> String {
        switch kind {
        case .overview:
            return String(localized: "settings.docs.kind_overview", table: "Inbox")
        case .domain:
            return String(localized: "settings.docs.kind_domain", table: "Inbox")
        case .invariant:
            return String(localized: "settings.docs.kind_invariant", table: "Inbox")
        case .decision:
            return String(localized: "settings.docs.kind_decision", table: "Inbox")
        case .runbook:
            return String(localized: "settings.docs.kind_runbook", table: "Inbox")
        case .external:
            return String(localized: "settings.docs.kind_external", table: "Inbox")
        }
    }

    static func localizedUpdatePhase(_ phase: UpdatePhase) -> String {
        switch phase {
        case .idle:
            return String(localized: "settings.update.phase_idle", table: "Inbox")
        case .checking:
            return String(localized: "settings.update.phase_checking", table: "Inbox")
        case .available:
            return String(localized: "settings.update.phase_available", table: "Inbox")
        case .staging:
            return String(localized: "settings.update.phase_staging", table: "Inbox")
        case .staged:
            return String(localized: "settings.update.phase_staged", table: "Inbox")
        case .draining:
            return String(localized: "settings.update.phase_draining", table: "Inbox")
        case .applying:
            return String(localized: "settings.update.phase_applying", table: "Inbox")
        case .rolledBack:
            return String(localized: "settings.update.phase_rolled_back", table: "Inbox")
        case .failed:
            return String(localized: "settings.update.phase_failed", table: "Inbox")
        }
    }

    static func localizedUpdateChannel(_ channel: UpdateChannel) -> String {
        switch channel {
        case .stable:
            return String(localized: "settings.update.channel_stable", table: "Inbox")
        case .beta:
            return String(localized: "settings.update.channel_beta", table: "Inbox")
        }
    }

    static func localizedApplyTarget(_ target: UpdateApplyTarget) -> String {
        switch target {
        case .desktopOnly:
            return String(localized: "settings.update.target_desktop_only", table: "Inbox")
        case .daemon:
            return String(localized: "settings.update.target_daemon", table: "Inbox")
        }
    }

    static func localizedDrainMode(_ mode: UpdateDrainMode) -> String {
        switch mode {
        case .waitActiveTurns:
            return String(localized: "settings.update.drain_wait_turns", table: "Inbox")
        case .hibernateNow:
            return String(localized: "settings.update.drain_hibernate_now", table: "Inbox")
        }
    }
}
