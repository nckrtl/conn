import DesignKit
import SwiftUI
import UIKit

struct InboxView: View {
    @Bindable var store: CoreStore
    let searchQuery: String
    @Binding var selectedProjectFilter: String?
    @Binding var environmentFilter: String?
    @Binding var settledExpanded: Bool
    let onSelectThread: (String, String) -> Void

    @Environment(\.connTheme) private var theme
    @State private var renameOwner: CoreStore?
    @State private var renamingThread: FfiThreadSummary?
    @State private var renameDraft = ""

    var body: some View {
        inboxList()
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .background(theme.background.ignoresSafeArea())
        .alert(
            "Rename Thread",
            isPresented: Binding(
                get: { renamingThread != nil },
                set: { if !$0 { renamingThread = nil } }
            )
        ) {
            TextField("Title", text: $renameDraft)
            Button("Cancel", role: .cancel) {
                renamingThread = nil
            }
            Button("Save") {
                if let target = renamingThread {
                    let newTitle = renameDraft
                    renamingThread = nil
                    Task {
                        await (renameOwner ?? store).renameThread(threadId: target.id, title: newTitle)
                    }
                }
            }
        }
    }

    struct ScopedRow: Identifiable {
        let thread: FfiThreadSummary
        let owner: CoreStore
        let project: FfiProject?
        var id: [String] { [owner.scope, thread.id] }
    }

    private func inboxList() -> some View {
        let owners = Self.owners(store, environmentFilter: environmentFilter)
        let projectChoices = Self.projectChoices(owners)
        let rows = Self.rows(
            owners: owners, projectFilter: selectedProjectFilter, query: searchQuery,
            attention: store.rolledUpAttention
        )
        let active = rows.filter { !$0.thread.settled }
        let settled = rows.filter { $0.thread.settled }
        let paged = owners.filter { ($0.shell?.olderSettledCount ?? 0) > 0 }
        let missing = paged.reduce(0) { $0 + Int($1.shell?.olderSettledCount ?? 0) }
        // The title, count and filter live in the navigation bar (`WorkspaceRootView.rootHeader`).
        return List {
            if active.isEmpty && settled.isEmpty && missing == 0 {
                if store.discoveredPrimary == store.environmentId && owners.allSatisfy({ $0.shell?.synchronized == true }) && store.discoveryError == nil { emptyState }
            } else {
                // Pinned threads first under a small caps PINNED heading, then the rest under
                // ACTIVE, each with its count (lab `ThreadListScreen`, Nick 2026-12-08).
                let pinned = active.filter { $0.thread.pinned }
                let unpinned = active.filter { !$0.thread.pinned }
                if !pinned.isEmpty {
                    groupHeading("Pinned", count: pinned.count, first: true)
                    ForEach(pinned) { row in threadGroup(row) }
                }
                if !unpinned.isEmpty {
                    groupHeading("Active", count: unpinned.count, first: pinned.isEmpty)
                    ForEach(unpinned) { row in threadGroup(row) }
                }
                if !settled.isEmpty || missing > 0 {
                    Button {
                        withAnimation(Kit.Motion.base) {
                            settledExpanded.toggle()
                        }
                    } label: {
                        GroupHeadingLabel(title: "Settled", count: settled.count + missing) {
                            ThreadGlyph(name: settledExpanded ? "chevron-down" : "chevron-right", size: 12)
                        }
                        .padding(.top, 24)
                        .padding(.bottom, 12)
                        .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .listRowInsets(EdgeInsets())
                    .listRowSeparator(.hidden)
                    .listRowBackground(theme.background)
                    .accessibilityIdentifier("inbox.settledHeader")

                    if settledExpanded {
                        ForEach(settled) { row in
                            threadRow(row.thread, owner: row.owner, project: row.project, settled: true)
                        }
                        if !paged.isEmpty {
                            Button("Load older threads") {
                                for owner in paged { owner.loadOlder() }
                            }
                            .disabled(!paged.contains(where: \.canLoadOlder))
                        }
                    }
                }
            }
        }
        .onChange(of: environmentFilter) { _, _ in
            if let key = selectedProjectFilter, projectChoices[key] == nil { selectedProjectFilter = nil }
        }
        .listStyle(.plain)
        // Rows hold their own spacing, so the subagent branches meet across rows.
        .listRowSpacing(0)
        .scrollContentBackground(.hidden)
        .background(theme.background)
        // The list runs under the navigation bar, softly blurred there; no edge at the bottom.
        .scrollEdgeEffectStyle(.soft, for: .top)
        .scrollEdgeEffectHidden(true, for: .bottom)
    }

    private func groupHeading(_ title: String, count: Int, first: Bool) -> some View {
        GroupHeadingLabel(title: title, count: count) { EmptyView() }
            // 12 below the title bar, 24 after the group above; 12 to the first row.
            .padding(.top, first ? 12 : 24)
            .padding(.bottom, 12)
            .listRowInsets(EdgeInsets())
            .listRowSeparator(.hidden)
            .listRowBackground(theme.background)
            .accessibilityAddTraits(.isHeader)
    }

    /// A thread row and its working subagents beneath it, each its own row.
    @ViewBuilder
    private func threadGroup(_ row: ScopedRow) -> some View {
        threadRow(row.thread, owner: row.owner, project: row.project, settled: false)
        let lost = Self.isLost(row.owner)
        ForEach(Array(row.thread.agents.enumerated()), id: \.element.id) { index, agent in
            Button {
                onSelectThread(agent.id, row.owner.scope)
            } label: {
                SubagentRowView(agent: agent, badge: lost ? .disconnected : .row(agent.status))
            }
            .buttonStyle(.plain)
            // The row holds its own 1pt above and below, so the branches of adjacent rows meet.
            .listRowInsets(EdgeInsets())
            .listRowSeparator(.hidden)
            .listRowBackground(BranchBackground(pieces: Self.agentBranch(
                last: index == row.thread.agents.count - 1, nested: agent.activeSubagents > 0)))
            .accessibilityIdentifier("inbox.subagent.\(agent.id)")
            if agent.activeSubagents > 0 {
                Button {
                    onSelectThread(agent.id, row.owner.scope)
                } label: {
                    NestedAgentsRowView(
                        count: agent.activeSubagents,
                        badge: lost ? .disconnected : .row(.working))
                }
                .buttonStyle(.plain)
                .listRowInsets(EdgeInsets())
                .listRowSeparator(.hidden)
                .listRowBackground(BranchBackground(pieces: Self.nestedBranch(
                    trunkContinues: index < row.thread.agents.count - 1)))
                .accessibilityIdentifier("inbox.subagent.\(agent.id).agents")
            }
        }
    }

    /// A subagent's cell: its elbow from the thread's trunk, which carries on unless it is the
    /// last; with subagents of its own, their branch starts 5pt below its 18pt glyph.
    fileprivate static func agentBranch(last: Bool, nested: Bool) -> [BranchShape.Piece] {
        [.elbow(x: BranchShape.threadTrunk, last: last)]
            + (nested ? [.stub(x: BranchShape.agentTrunk, belowMid: 14)] : [])
    }

    /// A nested "N subagents" cell: its elbow from the subagent's trunk, and the thread's trunk
    /// passing on to a later sibling.
    fileprivate static func nestedBranch(trunkContinues: Bool) -> [BranchShape.Piece] {
        [.elbow(x: BranchShape.agentTrunk, last: true)]
            + (trunkContinues ? [.through(x: BranchShape.threadTrunk)] : [])
    }

    /// The environment is switched on but lost: it failed, or is still reconnecting after its
    /// first retry (desktop's grace period). Its rows wear the red bolt.
    static func isLost(_ owner: CoreStore) -> Bool {
        switch owner.status {
        case .failed: true
        case let .reconnecting(attempt): attempt >= 2
        default: false
        }
    }

    private func threadRow(_ thread: FfiThreadSummary, owner: CoreStore, project: FfiProject?, settled: Bool) -> some View {
        Button {
            onSelectThread(thread.id, owner.scope)
        } label: {
            ThreadListV2RowView(
                thread: thread,
                projectTitle: thread.orbitProjectSlug ?? project?.title,
                settled: settled,
                badge: Self.isLost(owner) ? .disconnected : Self.badge(
                    thread, rolledUp: store.needsAttention(thread, owner: owner))
            )
        }
        .buttonStyle(.plain)
        // The row holds its own 2pt above and below (4pt between rows), so the branch to its
        // subagents starts inside it and meets theirs.
        .listRowInsets(EdgeInsets())
        .listRowSeparator(.hidden)
        // The branch to its subagents starts 5pt below its 20pt icon.
        .listRowBackground(BranchBackground(
            pieces: !settled && !thread.agents.isEmpty
                ? [.stub(x: BranchShape.threadTrunk, belowMid: 15)] : []))
        .accessibilityIdentifier(settled ? "inbox.settledThread.\(thread.id)" : "inbox.thread.\(thread.id)")
        .swipeActions(edge: .trailing, allowsFullSwipe: true) {
            Button {
                Task {
                    await owner.settleThread(threadId: thread.id, settled: !settled)
                }
            } label: {
                Label(settled ? "Un-settle" : "Settle", systemImage: settled ? "arrow.uturn.backward" : "checkmark")
            }
            .tint(settled ? .blue : .green)

            Button(role: .destructive) {
                Task {
                    await owner.deleteThread(threadId: thread.id)
                }
            } label: {
                Label("Delete", systemImage: "trash")
            }
        }
        .swipeActions(edge: .leading, allowsFullSwipe: false) {
            Button {
                Task {
                    await owner.pinThread(threadId: thread.id, pinned: !thread.pinned)
                }
            } label: {
                Label(thread.pinned ? "Unpin" : "Pin", systemImage: thread.pinned ? "pin.slash" : "pin")
            }
            .tint(.orange)

            if !thread.unread {
                Button {
                    Task {
                        await owner.markThreadUnread(threadId: thread.id)
                    }
                } label: {
                    Label("Unread", systemImage: "envelope.badge")
                }
                .tint(.indigo)
            }
        }
        .contextMenu {
            Button {
                Task {
                    await owner.pinThread(threadId: thread.id, pinned: !thread.pinned)
                }
            } label: {
                Label(thread.pinned ? "Unpin" : "Pin", systemImage: thread.pinned ? "pin.slash" : "pin")
            }

            Button {
                Task {
                    await owner.settleThread(threadId: thread.id, settled: !settled)
                }
            } label: {
                Label(settled ? "Un-settle" : "Settle", systemImage: settled ? "arrow.uturn.backward" : "checkmark")
            }

            if !thread.unread {
                Button {
                    Task {
                        await owner.markThreadUnread(threadId: thread.id)
                    }
                } label: {
                    Label("Mark Unread", systemImage: "envelope.badge")
                }
            }

            Button {
                renameOwner = owner
                renameDraft = thread.title
                renamingThread = thread
            } label: {
                Label("Rename", systemImage: "pencil")
            }

            Divider()

            Button(role: .destructive) {
                Task {
                    await owner.deleteThread(threadId: thread.id)
                }
            } label: {
                Label("Delete", systemImage: "trash")
            }
        }
    }

    /// The thread's own status; a child on another machine that asks the user, which only the
    /// merged inbox knows about, reads as a question when the thread asks nothing itself.
    static func badge(_ thread: FfiThreadSummary, rolledUp: Bool) -> RowBadge? {
        switch thread.rowStatus {
        case .approval, .question: return thread.rowStatus.map(RowBadge.row)
        default:
            if rolledUp { return .row(.question) }
            return thread.rowStatus.map(RowBadge.row)
        }
    }

    private var emptyState: some View {
        VStack(spacing: 4) {
            Text(searchQuery.isEmpty ? "No threads yet" : "No matching threads")
                .font(.system(size: 16, weight: .medium))
                .foregroundStyle(theme.foreground)
            if searchQuery.isEmpty {
                Text("Tap + to start a new thread.")
                    .font(.system(size: 15))
                    .foregroundStyle(theme.mutedForeground)
            }
        }
        .multilineTextAlignment(.center)
        .frame(maxWidth: .infinity)
        .padding(.horizontal, 32)
        .padding(.vertical, 40)
        .listRowInsets(EdgeInsets())
        .listRowSeparator(.hidden)
        .listRowBackground(theme.background)
    }

    static func owners(_ store: CoreStore, environmentFilter: String?) -> [CoreStore] {
        store.inboxOwners.filter { environmentFilter == nil || $0.scope == environmentFilter }
    }

    /// The project filter's choices: each project's title, keyed by its sidebar key.
    static func projectChoices(_ owners: [CoreStore]) -> [String: String] {
        owners.reduce(into: [String: String]()) { choices, owner in
            guard let snapshot = owner.shell else { return }
            for project in snapshot.projects { choices[project.id] = project.title }
            let hidden = Set(snapshot.hiddenThreadIds)
            for thread in snapshot.threads where !hidden.contains(thread.id) {
                if let slug = thread.orbitProjectSlug { choices[thread.sidebarProjectKey] = slug }
            }
        }
    }

    static func rows(
        owners: [CoreStore], projectFilter: String?, query searchQuery: String,
        attention: Set<FfiThreadKey>
    ) -> [ScopedRow] {
        let query = searchQuery.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        func flagged(_ row: ScopedRow) -> Bool {
            attention.contains(FfiThreadKey(environmentId: row.owner.environmentId ?? "", threadId: row.thread.id))
        }
        // Machines that share a thread id list it once: the first shown copy, unless a later
        // shown copy is the one a child's request flags.
        var masked = Set<String>()
        var listed: [String: Int] = [:]
        var rows: [ScopedRow] = []
        for owner in owners {
            guard let snapshot = owner.shell else { continue }
            let hidden = Set(snapshot.hiddenThreadIds)
            let projects = Dictionary(uniqueKeysWithValues: snapshot.projects.map { ($0.id, $0) })
            for thread in snapshot.threads where !masked.contains(thread.id) {
                // Subagents and delegated tasks open from their parent, never as inbox rows.
                if hidden.contains(thread.id) { continue }
                guard projectFilter == nil || thread.sidebarProjectKey == projectFilter else { continue }
                let project = projects[thread.projectId]
                if !query.isEmpty && ![thread.title, thread.branch, thread.orbitProjectSlug ?? project?.title]
                    .compactMap({ $0 }).contains(where: { $0.lowercased().contains(query) }) { continue }
                let row = ScopedRow(thread: thread, owner: owner, project: project)
                if let index = listed[thread.id] {
                    if flagged(row) && !flagged(rows[index]) { rows[index] = row }
                } else {
                    listed[thread.id] = rows.count
                    rows.append(row)
                }
            }
            masked.formUnion(hidden)
        }
        return rows.sorted {
            let lhs = $0.thread, rhs = $1.thread
            if lhs.orderGroup != rhs.orderGroup { return lhs.orderGroup < rhs.orderGroup }
            if lhs.orderKey != rhs.orderKey { return lhs.orderKey.utf8.lexicographicallyPrecedes(rhs.orderKey.utf8) }
            if lhs.orderTimeMs != rhs.orderTimeMs { return lhs.orderTimeMs > rhs.orderTimeMs }
            return lhs.id.utf8.lexicographicallyPrecedes(rhs.id.utf8)
        }
    }
}

/// The thread list's filter: environments and projects, behind the header's 44pt glass button.
struct InboxFilterMenu: View {
    @Bindable var store: CoreStore
    @Binding var environmentFilter: String?
    @Binding var selectedProjectFilter: String?

    var body: some View {
        let projectChoices = InboxView.projectChoices(InboxView.owners(store, environmentFilter: environmentFilter))
        Menu {
            Picker("Environments", selection: $environmentFilter) {
                Text("All environments").tag(nil as String?)
                Text(store.displayName.isEmpty ? "Local" : store.displayName).tag(Optional(""))
                ForEach(
                    store.linked.keys.sorted().filter { store.linked[$0]?.isUnlistedInstance == false },
                    id: \.self
                ) { scope in
                    Text(store.linked[scope]?.displayName ?? scope).tag(Optional(scope))
                        .accessibilityIdentifier("inbox.environment." + (store.linked[scope]?.fleetID ?? store.linked[scope]?.environmentId ?? scope))
                }
            }
            .pickerStyle(.inline)
            Picker("Projects", selection: $selectedProjectFilter) {
                Text("All projects").tag(nil as String?)
                ForEach(projectChoices.keys.sorted { (projectChoices[$0] ?? $0, $0) < (projectChoices[$1] ?? $1, $1) }, id: \.self) { key in
                    Text(projectChoices[key] ?? key).tag(Optional(key))
                }
            }
            .pickerStyle(.inline)
        } label: {
            WorkspaceFilterIcon()
        }.accessibilityLabel("Filter threads")
    }
}

// MARK: - ThreadListFiltersBar (1:1 port of ThreadListFilters.tsx)

// MARK: - ThreadListV2RowView (1:1 port of ThreadListV2Row)

private struct ThreadListV2RowView: View {
    let thread: FfiThreadSummary
    let projectTitle: String?
    let settled: Bool
    let badge: RowBadge?

    @Environment(\.connTheme) private var theme

    /// Lab `ThreadListScreen`: one 44pt line, a 20pt project icon, 12 to the 16pt title. Rows show
    /// no details line, as on desktop.
    private let iconSize: CGFloat = 20

    var body: some View {
        HStack(alignment: .center, spacing: 12) {
            ProjectFaviconView(title: projectTitle, size: iconSize)
                .opacity(settled ? 0.6 : 1)
                // Settled rows draw no badge, pending attention included, as in GPUI and web.
                .rowStatusBadge(settled ? nil : badge)

            Text(thread.title.isEmpty ? "Untitled thread" : thread.title)
                .font(.system(size: 16, weight: settled ? .regular : .medium))
                .foregroundStyle(settled ? theme.mutedForeground : theme.foreground)
                .lineLimit(1)
                .truncationMode(.tail)
                .frame(maxWidth: .infinity, alignment: .leading)
        }
        .frame(height: 44)
        // Inset 8 from the screen edges, 4 before the icon and 8 after the title.
        .padding(EdgeInsets(top: 0, leading: 4, bottom: 0, trailing: 8))
        .padding(.horizontal, 8)
        .padding(.vertical, 2)
        .contentShape(Rectangle())
    }
}

/// A subagent's own working subagents, folded into one deeper row (lab `.m-subagent-nested`): the
/// agent glyph and "N subagents", its elbow from the subagent's icon. The thread's trunk passes on
/// to a later sibling.
private struct NestedAgentsRowView: View {
    let count: UInt32
    let badge: RowBadge

    @Environment(\.connTheme) private var theme

    var body: some View {
        HStack(spacing: 12) {
            Image("badge-agent")
                .resizable()
                .renderingMode(.template)
                .foregroundStyle(theme.mutedForeground)
                .frame(width: 18, height: 18)
                .frame(width: 20, height: 20)
                .rowStatusBadge(badge)
            Text("\(count) \(count == 1 ? "subagent" : "subagents")")
                .font(.system(size: 16))
                .foregroundStyle(theme.mutedForeground)
                .lineLimit(1)
                .frame(maxWidth: .infinity, alignment: .leading)
        }
        .frame(height: 44)
        .padding(EdgeInsets(top: 0, leading: 68, bottom: 0, trailing: 8))
        .padding(.horizontal, 8)
        .padding(.vertical, 1)
        .contentShape(Rectangle())
    }
}

/// One row's pieces of the subagent tree, drawn from the row's own size so adjacent pieces always
/// meet, whatever height the list gives the row. Trunks sit under an icon's centre: the thread's
/// at 21.5pt from the screen edge, a subagent's at 53.5pt. An elbow is an 8pt rounded turn at the
/// row's middle, 12pt long, toward the row's icon. Trunks run 1pt past the row's edges so rounding
/// never leaves a gap.
private struct BranchShape: Shape {
    enum Piece {
        /// From `belowMid` under the row's middle (5pt below its centred icon) to the bottom edge.
        case stub(x: CGFloat, belowMid: CGFloat)
        /// The elbow into this row; the trunk carries on to the next row unless `last`.
        case elbow(x: CGFloat, last: Bool)
        /// A trunk passing the row on its way to a later sibling.
        case through(x: CGFloat)
    }
    static let threadTrunk: CGFloat = 21.5
    static let agentTrunk: CGFloat = 53.5
    let pieces: [Piece]

    func path(in rect: CGRect) -> Path {
        var path = Path()
        let radius: CGFloat = 8
        for piece in pieces {
            switch piece {
            case let .stub(x, belowMid):
                path.move(to: CGPoint(x: x, y: rect.midY + belowMid))
                path.addLine(to: CGPoint(x: x, y: rect.maxY + 1))
            case let .elbow(x, last):
                let mid = rect.midY
                path.move(to: CGPoint(x: x, y: rect.minY - 1))
                path.addLine(to: CGPoint(x: x, y: mid - radius))
                path.addQuadCurve(to: CGPoint(x: x + radius, y: mid), control: CGPoint(x: x, y: mid))
                path.addLine(to: CGPoint(x: x + 12, y: mid))
                if !last {
                    path.move(to: CGPoint(x: x, y: mid - radius))
                    path.addLine(to: CGPoint(x: x, y: rect.maxY + 1))
                }
            case let .through(x):
                path.move(to: CGPoint(x: x, y: rect.minY - 1))
                path.addLine(to: CGPoint(x: x, y: rect.maxY + 1))
            }
        }
        return path
    }
}

/// A list cell's background with its pieces of the subagent tree. As `listRowBackground` it
/// covers the whole cell, whatever height or padding the list gives it, so adjacent pieces meet.
private struct BranchBackground: View {
    let pieces: [BranchShape.Piece]
    @Environment(\.connTheme) private var theme

    var body: some View {
        ZStack {
            theme.background
            if !pieces.isEmpty { branch }
        }
    }

    private var branch: some View {
        BranchShape(pieces: pieces)
            .stroke(theme.mutedForeground.mix(with: theme.background, by: 0.65), lineWidth: 1)
            .allowsHitTesting(false)
    }
}

/// A working subagent under its thread (lab `.m-subagent`): 44pt, its provider icon where the
/// title column starts, joined to the thread's icon by a branch with a rounded elbow.
private struct SubagentRowView: View {
    let agent: FfiActiveAgent
    let badge: RowBadge

    @Environment(\.connTheme) private var theme

    var body: some View {
        HStack(spacing: 12) {
            ProviderIcon(driver: agent.provider, size: 18)
                .frame(width: 20, height: 20)
                .rowStatusBadge(badge)
            Text(agent.title.isEmpty ? "Subagent" : agent.title)
                .font(.system(size: 16))
                .foregroundStyle(theme.mutedForeground)
                .lineLimit(1)
                .truncationMode(.tail)
                .frame(maxWidth: .infinity, alignment: .leading)
        }
        .frame(height: 44)
        .padding(EdgeInsets(top: 0, leading: 36, bottom: 0, trailing: 8))
        .padding(.horizontal, 8)
        .padding(.vertical, 1)
        // The elbow meets the icon's middle: the row's middle.
        .contentShape(Rectangle())
    }
}

/// A group heading: small caps title, a hairline to the edge, then the count (lab
/// `.m-pinned-heading`). The title starts on the project icons' edge, the count ends on the rows'.
struct GroupHeadingLabel<Trailing: View>: View {
    let title: String
    let count: Int
    @ViewBuilder let trailing: () -> Trailing
    @Environment(\.connTheme) private var theme

    var body: some View {
        HStack(spacing: 8) {
            Text(title.uppercased())
                .font(.system(size: 11, weight: .semibold))
                .tracking(0.66)
            Rectangle().fill(theme.border.opacity(0.45)).frame(height: 1)
            Text("\(count)")
                .font(.system(size: 11, weight: .semibold).monospacedDigit())
            trailing()
        }
        .foregroundStyle(theme.mutedForeground)
        .frame(height: 14)
        .padding(.leading, 12)
        .padding(.trailing, 16)
    }
}

/// What a row's corner badge says: the core's row status, or the lost-connection bolt that beats
/// every other status (desktop `RowStatus`, `status_badge`).
enum RowBadge: Equatable {
    case disconnected
    case row(FfiRowStatus)

    /// Glyph and colour, as desktop's badge: blue work, pink goal, green met, red failure or a
    /// lost machine, amber question, grey waits. Done draws nothing.
    func look(_ theme: ConnTheme) -> (glyph: String, color: Color, label: String)? {
        switch self {
        case .disconnected: ("fast", theme.destructive, "Disconnected")
        case let .row(status):
            switch status {
            case .working: ("circle-dashed-dot", theme.info, "Working")
            case .waiting: ("clock", theme.mutedForeground, "Waiting")
            case .approval: ("clock", theme.mutedForeground, "Waiting on your approval")
            case .question: ("help", theme.warning, "Waiting on your answer")
            case .failed: ("error-circle", theme.destructive, "Failed")
            case .goalChecking: ("circle-dashed-dot", theme.goal, "Checking the goal")
            case .goalActive: ("circle-dashed-dot", theme.goal, "Goal set")
            case .goalPaused: ("pause", theme.goal, "Goal paused")
            case .goalLimited: ("warning", theme.goal, "Goal hit a limit")
            case .goalMet: ("check-circle", theme.success, "Goal met")
            case .goalBlocked: ("error-circle", theme.destructive, "Goal blocked")
            case .goalRunFailed: ("error-circle", theme.destructive, "Goal run failed")
            case .done: nil
            }
        }
    }

    /// Work in progress turns once every 8s.
    var turns: Bool { self == .row(.working) || self == .row(.goalChecking) }
}

extension View {
    /// Desktop's badge on the icon's top-right corner: a 12pt glyph in a 2pt ring of the surface,
    /// centred 1pt inside the corner.
    func rowStatusBadge(_ badge: RowBadge?, ring: Color? = nil) -> some View {
        overlay(alignment: .topTrailing) {
            if let badge { RowStatusBadgeView(badge: badge, ring: ring).offset(x: 7, y: -7) }
        }
    }
}

private struct RowStatusBadgeView: View {
    let badge: RowBadge
    var ring: Color?
    @Environment(\.connTheme) private var theme
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @Environment(\.scenePhase) private var scenePhase

    /// Motion stops under Reduce Motion and while the app is not in front.
    private var turning: Bool { badge.turns && !reduceMotion && scenePhase == .active }

    var body: some View {
        if let look = badge.look(theme) {
            TurningGlyph(name: "badge-" + look.glyph, color: UIColor(look.color), turning: turning)
                .frame(width: 12, height: 12)
                .padding(2)
                .background(ring ?? theme.background, in: Circle())
                .accessibilityElement()
                .accessibilityLabel(look.label)
        }
    }
}

/// A glyph Core Animation turns once every 8s, as desktop's `turning` layers do
/// (`TURN_SECONDS`): one render-server animation, so a turning badge costs the app no frame and
/// a row redraw never restarts or speeds up the turn.
private struct TurningGlyph: UIViewRepresentable {
    let name: String
    let color: UIColor
    let turning: Bool

    private static let key = "conn.turn"
    private static let turnSeconds: CFTimeInterval = 8

    func makeUIView(context: Context) -> UIImageView {
        let view = UIImageView()
        view.contentMode = .scaleAspectFit
        view.setContentHuggingPriority(.defaultLow, for: .horizontal)
        view.setContentHuggingPriority(.defaultLow, for: .vertical)
        view.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        view.setContentCompressionResistancePriority(.defaultLow, for: .vertical)
        return view
    }

    func updateUIView(_ view: UIImageView, context: Context) {
        view.image = UIImage(named: name)?.withRenderingMode(.alwaysTemplate)
        view.tintColor = color
        let layer = view.layer
        if turning {
            // Keep a running turn: adding it again would restart it.
            guard layer.animation(forKey: Self.key) == nil else { return }
            let turn = CABasicAnimation(keyPath: "transform.rotation.z")
            turn.fromValue = 0
            turn.toValue = 2 * Double.pi
            turn.duration = Self.turnSeconds
            turn.repeatCount = .infinity
            turn.timingFunction = CAMediaTimingFunction(name: .linear)
            turn.isRemovedOnCompletion = false
            layer.add(turn, forKey: Self.key)
        } else {
            layer.removeAnimation(forKey: Self.key)
        }
    }
}

// MARK: - ProjectFaviconView (1:1 port of ProjectFavicon.tsx + projectIdentity.ts)

func isScratchProjectTitle(_ title: String?) -> Bool {
    guard let t = title?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() else { return true }
    return t.isEmpty || t == "no project" || t == "general" || t == "scratch"
}

struct ProjectFaviconView: View {
    let title: String?
    let size: CGFloat
    @Environment(\.connTheme) private var theme
    @Environment(\.colorScheme) private var colorScheme

    var body: some View {
        if title?.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ?? true {
            ConnIcon("text.bubble")
                .font(.system(size: size * 0.85))
                .foregroundStyle(theme.mutedForeground)
                .frame(width: size, height: size)
        } else {
            let name = title ?? ""
            let monogram = deriveProjectMonogram(name)
            let accent = deriveProjectColor(name, isDark: colorScheme == .dark)
            ZStack {
                RoundedRectangle(cornerRadius: size * 0.25, style: .continuous)
                    .fill(accent.opacity(0.16))
                Text(monogram)
                    .font(.system(size: size * 0.515, weight: .bold, design: .monospaced))
                    .foregroundStyle(accent)
                    .lineLimit(1)
            }
            .frame(width: size, height: size)
        }
    }
}

private func deriveProjectMonogram(_ projectName: String) -> String {
    let words = projectName
        .precomposedStringWithCompatibilityMapping
        .trimmingCharacters(in: .whitespacesAndNewlines)
        .components(separatedBy: CharacterSet.alphanumerics.inverted)
        .filter { !$0.isEmpty }
    guard let firstWord = words.first else { return "PR" }
    let chars = Array(firstWord)
    let first = chars.first ?? "P"
    let second: Character =
        chars.dropFirst().first(where: { $0.isNumber })
        ?? (words.count > 1 ? words.last?.first : chars.last)
        ?? first
    return String([first, second]).uppercased()
}

private func deriveProjectColor(_ projectName: String, isDark: Bool) -> Color {
    let darkHex: [UInt32] = [
        0x9ca3af, 0xf87171, 0xfb923c, 0xfbbf24, 0xfacc15, 0xa3e635,
        0x4ade80, 0x34d399, 0x2dd4bf, 0x22d3ee, 0x38bdf8, 0x60a5fa,
        0x818cf8, 0xa78bfa, 0xc084fc, 0xe879f9, 0xf472b6, 0xfb7185,
    ]
    let lightHex: [UInt32] = [
        0x4b5563, 0xdc2626, 0xea580c, 0xd97706, 0xca8a04, 0x65a30d,
        0x16a34a, 0x059669, 0x0d9488, 0x0891b2, 0x0284c7, 0x2563eb,
        0x4f46e5, 0x7c3aed, 0x9333ea, 0xc026d3, 0xdb2777, 0xe11d48,
    ]
    let seed = projectName.precomposedStringWithCompatibilityMapping.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
    var index = 0
    for scalar in (seed.isEmpty ? "project" : seed).unicodeScalars {
        index = (index * 31 + Int(scalar.value)) % darkHex.count
    }
    let hex = isDark ? darkHex[index] : lightHex[index]
    return Color(
        .sRGB,
        red: Double((hex >> 16) & 0xFF) / 255.0,
        green: Double((hex >> 8) & 0xFF) / 255.0,
        blue: Double(hex & 0xFF) / 255.0,
        opacity: 1.0
    )
}

func parseISODate(from raw: String?) -> Date? {
    guard let raw, !raw.isEmpty else { return nil }
    let fractional = ISO8601DateFormatter()
    fractional.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
    if let d = fractional.date(from: raw) { return d }
    let plain = ISO8601DateFormatter()
    plain.formatOptions = [.withInternetDateTime]
    return plain.date(from: raw)
}

/// Whole-minute relative time matching Expo's thread row rule ("0m", "23m", "2h", "3d").
func wholeMinuteRelativeTime(from date: Date) -> String {
    let seconds = max(0, Int(Date().timeIntervalSince(date)))
    let minutes = seconds / 60
    if minutes < 60 { return "\(minutes)m" }
    let hours = minutes / 60
    if hours < 24 { return "\(hours)h" }
    let days = hours / 24
    return "\(days)d"
}

/// Lab `StatusDot.css` states: blue working, grey waiting, green done, red failed, amber limited.
/// `attention` is GPUI's yellow approval/question dot (`RowStatus::dot_color`, `--color-warning`).
enum StatusDotTone {
    case working, waiting, attention, done, failed, limited, merged

    func color(_ theme: ConnTheme, dark: Bool) -> Color {
        switch self {
        case .working: dark ? rgb(0x00BCFF) : rgb(0x0084D1) // sky-400 / sky-600
        case .waiting: theme.mutedForeground // --color-foreground-tertiary
        case .attention: theme.warning // --color-warning
        case .done: dark ? rgb(0x00D492) : rgb(0x009966) // emerald-400 / emerald-600
        case .failed: dark ? rgb(0xFF6467) : rgb(0xC10007) // --color-danger-foreground
        case .limited: dark ? rgb(0xFFB900) : rgb(0xBB4D00) // --color-warning-foreground
        case .merged: dark ? rgb(0xA684FF) : rgb(0x7F22FE) // violet-400 / violet-600
        }
    }
}

private func rgb(_ hex: UInt32) -> Color {
    Color(.sRGB, red: Double((hex >> 16) & 0xFF) / 255, green: Double((hex >> 8) & 0xFF) / 255,
          blue: Double(hex & 0xFF) / 255, opacity: 1)
}

extension View {
    /// `ring` is the colour the dot is cut out of; the screen colour by default.
    func projectStatusDot(_ tone: StatusDotTone?, ring: Color? = nil) -> some View {
        overlay(alignment: .topTrailing) {
            if let tone { ProjectStatusDot(tone: tone, ring: ring) }
        }
    }

    func projectStatusDot(_ color: Color?) -> some View {
        overlay(alignment: .topTrailing) {
            if let color { ProjectStatusDot(fill: color) }
        }
    }
}

/// A 6pt dot in a 2pt ring of the surface colour, hanging 4pt past the icon's top-right corner.
private struct ProjectStatusDot: View {
    var tone: StatusDotTone?
    var fill: Color?
    var ring: Color?
    @Environment(\.connTheme) private var theme
    @Environment(\.colorScheme) private var colorScheme
    var body: some View {
        Circle().fill(fill ?? tone?.color(theme, dark: colorScheme == .dark) ?? theme.mutedForeground)
            .frame(width: 6, height: 6)
            .padding(2).background(ring ?? theme.background, in: Circle()).offset(x: 4, y: -4)
    }
}

#if DEBUG
/// Debug builds only (`-inboxBranchFixture`): fixture threads and subagents in the inbox's own
/// cell setup (plain List, buttons, zero insets, branch backgrounds), to check the subagent tree
/// in a simulator without a server.
struct InboxBranchFixture: View {
    @Environment(\.connTheme) private var theme

    var body: some View {
        List {
            ForEach(Self.threads, id: \.id) { thread in
                Button {} label: {
                    ThreadListV2RowView(thread: thread, projectTitle: "apps", settled: false, badge: thread.rowStatus.map(RowBadge.row))
                }
                .buttonStyle(.plain)
                .listRowInsets(EdgeInsets())
                .listRowSeparator(.hidden)
                .listRowBackground(BranchBackground(
                    pieces: thread.agents.isEmpty ? [] : [.stub(x: BranchShape.threadTrunk, belowMid: 15)]))
                ForEach(Array(thread.agents.enumerated()), id: \.element.id) { index, agent in
                    Button {} label: {
                        SubagentRowView(agent: agent, badge: .row(agent.status))
                    }
                    .buttonStyle(.plain)
                    .listRowInsets(EdgeInsets())
                    .listRowSeparator(.hidden)
                    .listRowBackground(BranchBackground(pieces: InboxView.agentBranch(
                        last: index == thread.agents.count - 1, nested: agent.activeSubagents > 0)))
                    if agent.activeSubagents > 0 {
                        Button {} label: {
                            NestedAgentsRowView(count: agent.activeSubagents, badge: .row(.working))
                        }
                        .buttonStyle(.plain)
                        .listRowInsets(EdgeInsets())
                        .listRowSeparator(.hidden)
                        .listRowBackground(BranchBackground(pieces: InboxView.nestedBranch(
                            trunkContinues: index < thread.agents.count - 1)))
                    }
                }
            }
        }
        .listStyle(.plain)
        .listRowSpacing(0)
        .scrollContentBackground(.hidden)
        .background(theme.background.ignoresSafeArea())
    }

    private static func agent(_ id: String, _ title: String, _ status: FfiRowStatus, nested: UInt32 = 0) -> FfiActiveAgent {
        FfiActiveAgent(id: id, title: title, provider: "claudeAgent", status: status, activeSubagents: nested)
    }

    private static func thread(_ id: String, _ title: String, _ status: FfiRowStatus?, _ agents: [FfiActiveAgent]) -> FfiThreadSummary {
        FfiThreadSummary(
            orderGroup: 0, orderKey: id, orderTimeMs: 0, sidebarProjectKey: "apps", orbitProjectSlug: "apps",
            id: id, projectId: "apps", title: title, branch: nil, activity: .working, updatedAt: nil,
            settled: false, pinned: false, unread: false, failureMessage: nil, usageLimited: false,
            provider: "claudeAgent", model: nil, effort: nil, rowStatus: status, agents: agents)
    }

    static let threads: [FfiThreadSummary] = [
        thread("t1", "apps", .waiting, [
            agent("a1", "Omega review orchestrator: review every family", .waiting),
            agent("a2", "Omega orchestrator: slices 1–3 to completion", .waiting, nested: 2),
            agent("a3", "Omega orchestrator: slice 4 to completion", .working),
        ]),
        thread("t2", "Map Stalled Orbit Threads and PRs", .waiting, [
            agent("b1", "Scan open PRs for stalled checks", .working),
            agent("b2", "List threads idle for a day", .waiting, nested: 1),
        ]),
        thread("t3", "Upstream Features and AI CLI Upgrades", .working, []),
    ]
}
#endif
