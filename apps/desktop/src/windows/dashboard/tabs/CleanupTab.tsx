import type { Dispatch, SetStateAction } from 'react';
import { EyeOff, FolderOpen, Lock, Search, ShieldCheck, ShieldPlus, Trash2 } from 'lucide-react';
import type { CleanerConfig_Serialize, ScanItem, ScanResult } from '../../../bindings';
import { agentLabel, formatBytes, normalizePathForCompare } from '../../../utils/format';
import type { Dict } from '../../../utils/i18n';

const AGENT_COLORS = [
  'bg-agent-clay',
  'bg-agent-olive',
  'bg-agent-ochre',
  'bg-agent-sage',
  'bg-agent-taupe',
];

export interface CleanupTabProps {
  t: Dict;
  loading: boolean;
  busy: boolean;
  config: CleanerConfig_Serialize | null;
  totalDiskUsageBytes: number;
  diskBreakdownAgents: ScanResult[];
  rawItems: ScanItem[];
  allItems: ScanItem[];
  selectedAgent: string;
  setSelectedAgent: Dispatch<SetStateAction<string>>;
  recFilter: 'all' | 'recommended' | 'optional' | 'exempt';
  setRecFilter: Dispatch<SetStateAction<'all' | 'recommended' | 'optional' | 'exempt'>>;
  searchQuery: string;
  setSearchQuery: Dispatch<SetStateAction<string>>;
  selectedIds: Set<string>;
  setSelectedIds: Dispatch<SetStateAction<Set<string>>>;
  selectedBytes: number;
  recCount: number;
  optCount: number;
  exemptCount: number;
  toggleItem: (id: string) => void;
  onMoveToTrash: () => void;
  onRequestPermanentDelete: () => void;
  onIgnorePath: (path: string) => void;
  onIgnoreAgent: (agent: string) => void;
  onRevealPath: (path: string) => void;
}

export function CleanupTab({
  t,
  loading,
  busy,
  config,
  totalDiskUsageBytes,
  diskBreakdownAgents,
  rawItems,
  allItems,
  selectedAgent,
  setSelectedAgent,
  recFilter,
  setRecFilter,
  searchQuery,
  setSearchQuery,
  selectedIds,
  setSelectedIds,
  selectedBytes,
  recCount,
  optCount,
  exemptCount,
  toggleItem,
  onMoveToTrash,
  onRequestPermanentDelete,
  onIgnorePath,
  onIgnoreAgent,
  onRevealPath,
}: CleanupTabProps) {
  const safeTotalDisk = Math.max(1, totalDiskUsageBytes);
  const ignoredPathSet = new Set((config?.ignored_paths ?? []).map(normalizePathForCompare));
  const ignoredAgentSet = new Set(
    (config?.ignored_agents ?? []).map((a) => a.trim().toLowerCase()),
  );

  return (
    <div className="space-y-4">
      {diskBreakdownAgents.length > 0 && (
        <div className="panel p-5">
          <div className="mb-3 flex items-center justify-between text-xs">
            <span className="font-medium text-body">{t.breakdownTitle}</span>
            <span className="text-muted tabular-nums">
              {t.totalLabel(formatBytes(totalDiskUsageBytes))}
            </span>
          </div>
          <div className="flex h-2.5 w-full overflow-hidden rounded-full bg-line-soft">
            {diskBreakdownAgents.map((a, idx) => {
              const pct = Math.max(1.5, ((a.diskUsageBytes ?? 0) / safeTotalDisk) * 100);
              return (
                <button
                  key={a.agent}
                  type="button"
                  onClick={() => setSelectedAgent((prev) => (prev === a.agent ? 'all' : a.agent))}
                  title={`${agentLabel(a.agent)}: ${formatBytes(a.diskUsageBytes)}`}
                  className={`${AGENT_COLORS[idx % AGENT_COLORS.length]} h-full cursor-pointer transition-opacity duration-200 hover:opacity-80 ${
                    selectedAgent !== 'all' && selectedAgent !== a.agent ? 'opacity-25' : ''
                  }`}
                  style={{ width: `${pct}%` }}
                />
              );
            })}
          </div>
          <div className="mt-3 flex flex-wrap gap-2 text-[11px] text-muted">
            {diskBreakdownAgents.slice(0, 10).map((a, idx) => (
              <button
                key={a.agent}
                type="button"
                onClick={() => setSelectedAgent((prev) => (prev === a.agent ? 'all' : a.agent))}
                className={`flex cursor-pointer items-center gap-1.5 rounded-lg px-2 py-1 transition-colors ${
                  selectedAgent === a.agent
                    ? 'bg-accent-soft text-accent-strong'
                    : 'hover:bg-line-soft hover:text-ink'
                }`}
              >
                <span
                  className={`h-2 w-2 rounded-full ${AGENT_COLORS[idx % AGENT_COLORS.length]}`}
                />
                <span>{agentLabel(a.agent)}</span>
                <span className="text-subtle tabular-nums">{formatBytes(a.diskUsageBytes)}</span>
              </button>
            ))}
          </div>
        </div>
      )}

      <div className="panel flex flex-wrap items-center justify-between gap-3 p-3">
        <div className="flex flex-wrap items-center gap-2">
          <div className="flex rounded-[10px] border border-line bg-canvas p-1">
            {(
              [
                ['all', t.filterAll(rawItems.length)],
                ['recommended', t.filterRec(recCount)],
                ['optional', t.filterOpt(optCount)],
                ['exempt', t.filterExempt(exemptCount)],
              ] as const
            ).map(([k, label]) => (
              <button
                key={k}
                type="button"
                aria-pressed={recFilter === k}
                onClick={() => setRecFilter(k)}
                className={`rounded-lg px-3 py-1.5 text-xs font-medium transition-colors ${
                  recFilter === k
                    ? 'bg-surface text-ink shadow-sm ring-1 ring-line'
                    : 'text-muted hover:text-ink'
                }`}
              >
                {label}
              </button>
            ))}
          </div>

          <label className="field w-56">
            <Search className="h-3.5 w-3.5 shrink-0 text-subtle" />
            <input
              type="text"
              value={searchQuery}
              onChange={(e) => setSearchQuery(e.target.value)}
              placeholder={t.searchPlaceholder}
              aria-label={t.searchPlaceholder}
              className="w-full bg-transparent"
            />
          </label>
        </div>

        <div className="flex flex-wrap items-center gap-1.5">
          <button
            type="button"
            onClick={() =>
              setSelectedIds(
                new Set(
                  rawItems
                    .filter((i) => i.recommendation === 'recommended')
                    .map((i) => i.id),
                ),
              )
            }
            className="btn btn-ghost"
          >
            {t.selectRec}
          </button>
          <button
            type="button"
            onClick={() =>
              setSelectedIds((prev) => {
                const next = new Set(prev);
                for (const it of allItems) next.add(it.id);
                return next;
              })
            }
            className="btn btn-ghost"
          >
            {t.selectVisible}
          </button>
          <button
            type="button"
            onClick={() => setSelectedIds(new Set())}
            className="btn btn-ghost"
          >
            {t.clearSel}
          </button>
          <span className="mx-1 h-5 w-px bg-line" aria-hidden="true" />
          <button
            type="button"
            onClick={onMoveToTrash}
            disabled={busy || selectedIds.size === 0}
            className="btn btn-secondary"
          >
            <Trash2 className="h-3.5 w-3.5" />
            <span className="tabular-nums">
              {t.moveToTrash(selectedIds.size, formatBytes(selectedBytes))}
            </span>
          </button>
          <button
            type="button"
            onClick={onRequestPermanentDelete}
            disabled={busy || selectedIds.size === 0}
            className="btn btn-primary"
          >
            <Trash2 className="h-3.5 w-3.5" />
            <span>{t.deletePermanently}</span>
          </button>
        </div>
      </div>

      <div className="panel overflow-hidden">
        <div className="overflow-x-auto">
          <table className="w-full min-w-[820px] text-left text-xs">
            <thead className="border-b border-line bg-canvas/70 text-muted">
              <tr>
                <th className="w-12 px-4 py-3 font-medium">{t.colSelect}</th>
                <th className="px-3 py-3 font-medium">{t.colAgent}</th>
                <th className="px-3 py-3 font-medium">{t.colDesc}</th>
                <th className="px-3 py-3 font-medium">{t.colLevel}</th>
                <th className="px-3 py-3 text-right font-medium">{t.colSize}</th>
                <th className="px-4 py-3 text-right font-medium">{t.colActions}</th>
              </tr>
            </thead>
            <tbody className="divide-y divide-line-soft">
              {allItems.map((item) => {
                const isExempt = item.recommendation === 'exempt';
                const checked = selectedIds.has(item.id);
                const isPathIgnored =
                  ignoredPathSet.has(normalizePathForCompare(item.path)) ||
                  (isExempt &&
                    (item.recommendationReason.includes('忽略白名单') ||
                      item.recommendationReason.toLowerCase().includes('ignore list')));
                const isAgentIgnored = ignoredAgentSet.has(item.agent.trim().toLowerCase());
                return (
                  <tr
                    key={item.id}
                    onClick={() => toggleItem(item.id)}
                    className={`cursor-pointer transition-colors duration-150 hover:bg-canvas/60 ${
                      checked ? 'bg-accent-soft/45' : ''
                    } ${isExempt && !checked ? 'opacity-65' : ''}`}
                  >
                    <td className="px-4 py-3.5" onClick={(e) => e.stopPropagation()}>
                      <input
                        type="checkbox"
                        checked={checked}
                        aria-label={item.description}
                        onChange={() => toggleItem(item.id)}
                        className="checkbox"
                      />
                    </td>
                    <td className="px-3 py-3.5 font-medium whitespace-nowrap text-body">
                      {agentLabel(item.agent)}
                    </td>
                    <td className="max-w-md px-3 py-3.5">
                      <div className="font-medium text-ink">{item.description}</div>
                      <div className="mt-1 text-[11px] leading-relaxed text-muted">
                        {item.recommendationReason}
                      </div>
                      <div className="mt-1 truncate font-mono text-[11px] text-subtle">
                        {item.path}
                      </div>
                    </td>
                    <td className="px-3 py-3.5 whitespace-nowrap">
                      {item.recommendation === 'recommended' && (
                        <span className="badge badge-rec">{t.badgeRec}</span>
                      )}
                      {item.recommendation === 'optional' && (
                        <span className="badge badge-opt">{t.badgeOpt}</span>
                      )}
                      {item.recommendation === 'exempt' && (
                        <span className="badge badge-exempt">
                          <Lock className="h-2.5 w-2.5" />
                          {isPathIgnored ? t.ignoredBadge : t.badgeExempt}
                        </span>
                      )}
                    </td>
                    <td className="px-3 py-3.5 text-right font-medium whitespace-nowrap text-body tabular-nums">
                      {formatBytes(item.sizeBytes)}
                    </td>
                    <td
                      className="px-4 py-3.5 text-right whitespace-nowrap"
                      onClick={(e) => e.stopPropagation()}
                    >
                      <div className="inline-flex items-center justify-end gap-1">
                        <button
                          type="button"
                          disabled={busy}
                          onClick={() => onRevealPath(item.path)}
                          title={t.revealInFolder}
                          aria-label={t.revealInFolder}
                          className="icon-btn h-7 w-7"
                        >
                          <FolderOpen className="h-3.5 w-3.5" />
                        </button>
                        <button
                          type="button"
                          disabled={busy || isPathIgnored}
                          onClick={() => onIgnorePath(item.path)}
                          title={isPathIgnored ? t.ignoredBadge : t.ignorePath}
                          className="btn btn-ghost min-h-7 px-2 py-1 text-[11px]"
                        >
                          {isPathIgnored ? (
                            <ShieldCheck className="h-3.5 w-3.5 text-success" />
                          ) : (
                            <ShieldPlus className="h-3.5 w-3.5" />
                          )}
                          <span>{isPathIgnored ? t.ignoredBadge : t.ignorePath}</span>
                        </button>
                        <button
                          type="button"
                          disabled={busy || isAgentIgnored}
                          onClick={() => onIgnoreAgent(item.agent)}
                          title={`${t.ignoreAgent}: ${agentLabel(item.agent)}`}
                          aria-label={`${t.ignoreAgent}: ${agentLabel(item.agent)}`}
                          className="icon-btn h-7 w-7"
                        >
                          <EyeOff className="h-3.5 w-3.5" />
                        </button>
                      </div>
                    </td>
                  </tr>
                );
              })}
              {!loading && allItems.length === 0 && (
                <tr>
                  <td colSpan={6} className="py-14 text-center text-muted">
                    {t.noItems}
                  </td>
                </tr>
              )}
            </tbody>
          </table>
        </div>
      </div>
    </div>
  );
}
