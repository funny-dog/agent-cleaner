import { useState } from 'react';
import { ArchiveRestore, ChevronDown, ChevronUp, Sparkles } from 'lucide-react';
import type { CleanerConfig_Serialize, TrashManifest } from '../../../bindings';
import { agentLabel, formatBytes, formatTimeAgo } from '../../../utils/format';
import type { Dict, Lang } from '../../../utils/i18n';

export interface TrashTabProps {
  t: Dict;
  lang: Lang;
  busy: boolean;
  config: CleanerConfig_Serialize | null;
  trashBatches: TrashManifest[];
  onPruneTrash: () => void;
  onPurgeAll: () => void;
  onRestoreBatch: (batchId: string) => void;
  onPurgeBatch: (batchId: string) => void;
}

export function TrashTab({
  t,
  lang,
  busy,
  config,
  trashBatches,
  onPruneTrash,
  onPurgeAll,
  onRestoreBatch,
  onPurgeBatch,
}: TrashTabProps) {
  const [expandedIds, setExpandedIds] = useState<Set<string>>(new Set());

  const totalTrashBytes = trashBatches.reduce((sum, b) => sum + (b.totalBytes ?? 0), 0);
  const maxAgeDays = config?.trash_max_age_days ?? 30;
  const maxSizeMb = config?.trash_max_size_mb ?? 5120;
  const autoPrune = config?.auto_prune_trash ?? true;

  const toggleDetails = (batchId: string) => {
    setExpandedIds((prev) => {
      const next = new Set(prev);
      if (next.has(batchId)) next.delete(batchId);
      else next.add(batchId);
      return next;
    });
  };

  return (
    <div className="space-y-5">
      <div className="panel flex flex-wrap items-center justify-between gap-4 p-5">
        <div className="space-y-1">
          <p className="text-xs font-medium text-ink tabular-nums">
            {t.trashSummary(trashBatches.length, formatBytes(totalTrashBytes))}
          </p>
          <p className="text-xs leading-relaxed text-muted">
            {t.trashPolicy(maxAgeDays, maxSizeMb, autoPrune)}
          </p>
          <p className="text-[11px] text-subtle">{t.trashDesc}</p>
        </div>
        <div className="flex flex-wrap items-center gap-2">
          <button
            type="button"
            onClick={onPruneTrash}
            disabled={busy || trashBatches.length === 0}
            className="btn btn-secondary shrink-0"
          >
            <Sparkles className="h-3.5 w-3.5 text-accent" />
            <span>{t.trashPrune}</span>
          </button>
          <button
            type="button"
            onClick={onPurgeAll}
            disabled={busy || trashBatches.length === 0}
            className="btn btn-danger shrink-0"
          >
            {t.purgeAll}
          </button>
        </div>
      </div>

      <div className="space-y-3">
        {trashBatches.map((batch) => {
          const expanded = expandedIds.has(batch.batchId);
          return (
            <div key={batch.batchId} className="panel p-5">
              <div className="flex flex-wrap items-center justify-between gap-3">
                <div className="flex flex-wrap items-center gap-2">
                  <span className="font-mono text-sm font-semibold text-accent-strong">
                    {batch.batchId.slice(0, 8)}
                  </span>
                  <span className="text-xs text-muted tabular-nums">
                    · {formatTimeAgo(batch.timestamp, lang)} · {t.itemsUnit(batch.items.length)} ·{' '}
                    {formatBytes(batch.totalBytes)}
                  </span>
                </div>
                <div className="flex flex-wrap items-center gap-2">
                  <button
                    type="button"
                    onClick={() => toggleDetails(batch.batchId)}
                    className="btn btn-ghost"
                  >
                    {expanded ? (
                      <ChevronUp className="h-3.5 w-3.5" />
                    ) : (
                      <ChevronDown className="h-3.5 w-3.5" />
                    )}
                    <span>{expanded ? t.hideDetails : t.details}</span>
                  </button>
                  <button
                    type="button"
                    onClick={() => onRestoreBatch(batch.batchId)}
                    disabled={busy}
                    className="btn btn-secondary"
                  >
                    <ArchiveRestore className="h-3.5 w-3.5 text-success" />
                    <span>{t.restoreBatch}</span>
                  </button>
                  <button
                    type="button"
                    onClick={() => onPurgeBatch(batch.batchId)}
                    disabled={busy}
                    className="btn btn-danger"
                  >
                    {t.purgeBatch}
                  </button>
                </div>
              </div>
              {expanded && (
                <div className="mt-4 max-h-48 space-y-1.5 overflow-y-auto border-t border-line-soft pt-3 font-mono text-[11px] text-subtle">
                  {batch.items.map((it) => (
                    <div key={it.id} className="flex items-center justify-between gap-3">
                      <span className="truncate" title={it.originalPath}>
                        [{agentLabel(it.agent)}] {it.originalPath}
                      </span>
                      <span className="shrink-0 tabular-nums">{formatBytes(it.sizeBytes)}</span>
                    </div>
                  ))}
                </div>
              )}
            </div>
          );
        })}
        {trashBatches.length === 0 && (
          <div className="panel flex flex-col items-center px-6 py-14 text-center text-muted">
            <ArchiveRestore className="mb-3 h-6 w-6 text-subtle" />
            <span className="text-xs">{t.trashEmpty}</span>
          </div>
        )}
      </div>
    </div>
  );
}
