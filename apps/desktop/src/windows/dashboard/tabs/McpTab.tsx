import { AlertTriangle, CheckCircle2, Copy } from 'lucide-react';
import type { McpAuditReport_Serialize } from '../../../bindings';
import { agentLabel, baseName, formatBytes } from '../../../utils/format';
import type { Dict } from '../../../utils/i18n';

export interface McpTabProps {
  t: Dict;
  busy: boolean;
  coldThresholdDays: number;
  mcp: McpAuditReport_Serialize;
  onKillOrphan: (pid: number) => void;
  onKillAllOrphans: () => void;
}

export function McpTab({
  t,
  busy,
  coldThresholdDays,
  mcp,
  onKillOrphan,
  onKillAllOrphans,
}: McpTabProps) {
  const conflicts = mcp.conflicts ?? [];
  const duplicates = mcp.duplicates ?? [];

  return (
    <div className="space-y-5">
      {/* Orphan Processes */}
      <div className="panel p-6">
        <div className="flex flex-wrap items-start justify-between gap-4">
          <div>
            <h2 className="font-display text-2xl font-medium tracking-[-0.02em]">{t.mcpTitle}</h2>
            <p className="mt-1.5 max-w-3xl text-xs leading-relaxed text-muted">{t.mcpDesc}</p>
          </div>
          {mcp.orphanProcesses.length > 0 && (
            <button
              type="button"
              onClick={onKillAllOrphans}
              disabled={busy}
              className="btn btn-warning shrink-0"
            >
              {t.killAllOrphans}
            </button>
          )}
        </div>
        <div className="mt-5 space-y-2.5">
          {mcp.orphanProcesses.map((proc) => (
            <div
              key={proc.pid}
              className="flex items-center justify-between gap-4 rounded-xl border border-warning/25 bg-warning-soft/70 px-4 py-3 text-xs"
            >
              <div className="min-w-0 flex-1">
                <div className="flex flex-wrap items-center gap-2 font-semibold text-warning tabular-nums">
                  <span>PID {proc.pid}</span>
                  {proc.matchedAgent && (
                    <span className="badge badge-exempt">{agentLabel(proc.matchedAgent)}</span>
                  )}
                  <span>
                    {proc.matchedName ?? 'MCP Stdio Process'} (
                    {Math.max(1, Math.round((proc.rssKb ?? 0) / 1024))} MB)
                  </span>
                </div>
                <div className="mt-1 truncate font-mono text-[11px] text-muted">{proc.command}</div>
              </div>
              <button
                type="button"
                onClick={() => onKillOrphan(proc.pid)}
                disabled={busy}
                className="btn btn-warning shrink-0"
              >
                {t.killSafe}
              </button>
            </div>
          ))}
          {mcp.orphanProcesses.length === 0 && (
            <div className="flex items-center gap-2 rounded-xl bg-success-soft px-4 py-3 text-xs text-success">
              <CheckCircle2 className="h-4 w-4" />
              <span>{t.noOrphans}</span>
            </div>
          )}
        </div>
      </div>

      {/* Cross-Agent MCP Conflicts */}
      <div className="panel p-6">
        <div className="flex items-center gap-2">
          <AlertTriangle
            className={`h-4 w-4 ${conflicts.length > 0 ? 'text-warning' : 'text-subtle'}`}
          />
          <h3 className="font-display text-xl font-medium tracking-[-0.01em]">
            {t.conflictsTitle(conflicts.length)}
          </h3>
        </div>
        {conflicts.length > 0 && (
          <p className="mt-1.5 text-xs text-muted">{t.conflictDivergenceHint}</p>
        )}
        <div className="mt-4 space-y-3 text-xs">
          {conflicts.map((group, idx) => {
            const serverName = group[0]?.name ?? 'MCP';
            return (
              <div
                key={`${serverName}:${idx}`}
                className="rounded-xl border border-warning/25 bg-warning-soft/55 p-4"
              >
                <div className="font-semibold text-warning">{serverName}</div>
                <div className="mt-2.5 space-y-2">
                  {group.map((entry, eIdx) => {
                    const target = entry.command
                      ? [entry.command, ...(entry.args ?? [])].join(' ')
                      : entry.url || '';
                    return (
                      <div
                        key={`${entry.agent}:${entry.configPath}:${eIdx}`}
                        className="rounded-lg border border-line bg-surface px-3 py-2"
                      >
                        <div className="flex flex-wrap items-center gap-2">
                          <span className="badge badge-opt">{agentLabel(entry.agent)}</span>
                          <span className="badge badge-exempt uppercase">{entry.transport}</span>
                          <span className="break-all font-mono text-[11px] text-ink">{target}</span>
                        </div>
                        {entry.configPath && (
                          <div className="mt-1 break-all font-mono text-[10px] text-subtle">
                            {entry.configPath}
                          </div>
                        )}
                      </div>
                    );
                  })}
                </div>
              </div>
            );
          })}
          {conflicts.length === 0 && (
            <div className="flex items-center gap-2 rounded-xl bg-success-soft px-4 py-3 text-xs text-success">
              <CheckCircle2 className="h-4 w-4" />
              <span>{t.noConflicts}</span>
            </div>
          )}
        </div>
      </div>

      {/* Cross-Agent Duplicates (only when present) */}
      {duplicates.length > 0 && (
        <div className="panel p-6">
          <div className="flex items-center gap-2">
            <Copy className="h-4 w-4 text-subtle" />
            <h3 className="font-display text-xl font-medium tracking-[-0.01em]">
              {t.duplicatesTitle(duplicates.length)}
            </h3>
          </div>
          <div className="mt-4 space-y-2.5 text-xs">
            {duplicates.map((group, idx) => {
              const first = group[0];
              const agentsList = [...new Set(group.map((g) => agentLabel(g.agent)))].join(', ');
              return (
                <div
                  key={`${first?.name ?? 'dup'}:${idx}`}
                  className="rounded-xl border border-line bg-canvas/70 p-3"
                >
                  <div className="font-semibold text-ink">
                    {first?.name ?? 'MCP'} ·{' '}
                    <span className="font-normal text-muted">{agentsList}</span>
                  </div>
                  <div className="mt-1 truncate font-mono text-[11px] text-subtle">
                    {first?.command || first?.url || ''}
                  </div>
                </div>
              );
            })}
          </div>
        </div>
      )}

      {/* Dead Links & Cold Caches */}
      <div className="grid grid-cols-1 gap-5 md:grid-cols-2">
        <div className="panel p-6">
          <h3 className="font-display text-xl font-medium tracking-[-0.01em]">
            {t.deadLinks(mcp.deadLinks.length)}
          </h3>
          <div className="mt-4 space-y-2.5 text-xs">
            {mcp.deadLinks.map((d, idx) => (
              <div
                key={`${d.agent}:${d.name}:${idx}`}
                className="rounded-xl border border-danger/20 bg-danger-soft/60 p-3"
              >
                <span className="font-semibold text-danger">
                  [{agentLabel(d.agent)}] {d.name}
                </span>
                <div className="mt-1 break-all font-mono text-[11px] text-subtle">
                  {d.command || d.url || d.configPath}
                </div>
              </div>
            ))}
            {mcp.deadLinks.length === 0 && <p className="text-muted">{t.noDeadLinks}</p>}
          </div>
        </div>

        <div className="panel p-6">
          <h3 className="font-display text-xl font-medium tracking-[-0.01em]">
            {t.coldCaches(mcp.coldCaches.length, coldThresholdDays)}
          </h3>
          <div className="mt-4 max-h-56 space-y-2 overflow-y-auto text-xs">
            {mcp.coldCaches.map((c) => (
              <div
                key={c.path}
                className="flex items-center justify-between rounded-xl border border-line bg-canvas/70 px-3 py-2.5"
              >
                <span className="truncate font-mono text-[11px] text-body" title={c.path}>
                  [{c.source}] {baseName(c.path)} ({c.lastAccessDays ?? 0}d)
                </span>
                <span className="ml-3 shrink-0 text-muted tabular-nums">
                  {formatBytes(c.sizeBytes)}
                </span>
              </div>
            ))}
            {mcp.coldCaches.length === 0 && (
              <p className="text-muted">{t.noColdCaches(coldThresholdDays)}</p>
            )}
          </div>
        </div>
      </div>
    </div>
  );
}
