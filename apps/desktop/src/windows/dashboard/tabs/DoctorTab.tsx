import {
  CheckCircle2,
  History,
  RotateCcw,
  ShieldAlert,
  Trash2,
  Wrench,
} from 'lucide-react';
import type { BackupEntry, DoctorReport_Serialize } from '../../../bindings';
import { agentLabel, formatBytes, formatTimeAgo } from '../../../utils/format';
import type { Dict, Lang } from '../../../utils/i18n';

export interface DoctorTabProps {
  t: Dict;
  lang: Lang;
  busy: boolean;
  doctors: DoctorReport_Serialize[];
  backups: BackupEntry[];
  onFixAll: () => void;
  onFixSingle: (issueId: string) => void;
  onRestoreBackup: (backupId: string) => void;
  onDeleteBackup: (backupId: string) => void;
  onPruneBackups: () => void;
}

export function DoctorTab({
  t,
  lang,
  busy,
  doctors,
  backups,
  onFixAll,
  onFixSingle,
  onRestoreBackup,
  onDeleteBackup,
  onPruneBackups,
}: DoctorTabProps) {
  const autoFixableCount = doctors.reduce(
    (sum, doc) => sum + doc.issues.filter((i) => i.autoFixable).length,
    0,
  );

  return (
    <div className="space-y-5">
      <div className="panel flex flex-wrap items-center justify-between gap-4 p-5">
        <p className="max-w-3xl text-xs leading-relaxed text-muted">{t.doctorDesc}</p>
        <button
          type="button"
          onClick={onFixAll}
          disabled={busy || autoFixableCount === 0}
          className="btn btn-primary shrink-0"
        >
          <Wrench className="h-3.5 w-3.5" />
          <span>{t.doctorFixBtn}</span>
        </button>
      </div>

      <div className="grid grid-cols-1 gap-5 md:grid-cols-2">
        {doctors.map((doc) => (
          <div key={`${doc.agent}:${doc.path}`} className="panel p-5">
            <div className="flex items-center justify-between gap-3">
              <span className="font-display text-xl font-medium tracking-[-0.01em]">
                {agentLabel(doc.agent)}
              </span>
              {doc.healthy ? (
                <span className="badge badge-rec">
                  <CheckCircle2 className="h-3 w-3" /> {t.healthy}
                </span>
              ) : (
                <span className="badge badge-opt">
                  <ShieldAlert className="h-3 w-3" /> {t.issueCount(doc.issues.length)}
                </span>
              )}
            </div>
            <div className="mt-2 truncate font-mono text-[11px] text-subtle" title={doc.path}>
              {doc.path}
            </div>
            {doc.issues.length > 0 && (
              <div className="mt-4 space-y-2.5">
                {doc.issues.map((issue) => {
                  const isError = issue.severity === 'error';
                  const isInfo = issue.severity === 'info';
                  return (
                    <div
                      key={issue.id}
                      className={`flex flex-wrap items-center justify-between gap-2.5 rounded-xl border px-3 py-2.5 text-xs ${
                        isError
                          ? 'border-danger/25 bg-danger-soft/75 text-danger'
                          : isInfo
                            ? 'border-line bg-canvas text-body'
                            : 'border-warning/25 bg-warning-soft/75 text-warning'
                      }`}
                    >
                      <div className="min-w-0 flex-1 space-y-1">
                        <div className="flex flex-wrap items-center gap-1.5">
                          <span
                            className={`badge text-[10px] uppercase ${
                              isError
                                ? 'bg-danger/15 text-danger'
                                : isInfo
                                  ? 'badge-exempt'
                                  : 'bg-warning/15 text-warning'
                            }`}
                          >
                            {issue.severity}
                          </span>
                          {issue.autoFixable && (
                            <span className="badge badge-rec text-[10px]">{t.autoFixable}</span>
                          )}
                        </div>
                        <div className="leading-relaxed">{issue.message}</div>
                      </div>
                      {issue.autoFixable && (
                        <button
                          type="button"
                          onClick={() => onFixSingle(issue.id)}
                          disabled={busy}
                          className="btn btn-secondary min-h-7 shrink-0 px-2.5 py-1 text-[11px]"
                        >
                          <Wrench className="h-3 w-3" />
                          <span>{t.fixOne}</span>
                        </button>
                      )}
                    </div>
                  );
                })}
              </div>
            )}
          </div>
        ))}
      </div>

      {/* Config Backup History & Rollback */}
      <div className="panel p-6">
        <div className="flex flex-wrap items-start justify-between gap-4">
          <div>
            <div className="flex items-center gap-2">
              <History className="h-4 w-4 text-accent" />
              <h3 className="font-display text-xl font-medium tracking-[-0.01em]">
                {t.backupsTitle(backups.length)}
              </h3>
            </div>
            <p className="mt-1 text-xs text-muted">{t.backupsDesc}</p>
          </div>
          <button
            type="button"
            onClick={onPruneBackups}
            disabled={busy || backups.length === 0}
            className="btn btn-secondary shrink-0"
          >
            {t.backupPrune}
          </button>
        </div>

        <div className="mt-4 space-y-2.5">
          {backups.map((b) => (
            <div
              key={b.id}
              className="flex flex-wrap items-center justify-between gap-3 rounded-xl border border-line bg-canvas/70 px-4 py-3 text-xs"
            >
              <div className="min-w-0 flex-1">
                <div className="break-all font-mono font-medium text-ink">{b.originalPath}</div>
                <div className="mt-1 font-mono text-[11px] text-subtle tabular-nums">
                  {b.id.slice(0, 8)} · {formatTimeAgo(b.createdAtMs, lang)} ·{' '}
                  {formatBytes(b.sizeBytes)}
                </div>
              </div>
              <div className="flex shrink-0 items-center gap-2">
                <button
                  type="button"
                  onClick={() => onRestoreBackup(b.id)}
                  disabled={busy}
                  className="btn btn-secondary"
                >
                  <RotateCcw className="h-3.5 w-3.5 text-success" />
                  <span>{t.backupRestore}</span>
                </button>
                <button
                  type="button"
                  onClick={() => onDeleteBackup(b.id)}
                  disabled={busy}
                  className="btn btn-danger"
                >
                  <Trash2 className="h-3.5 w-3.5" />
                  <span>{t.backupDelete}</span>
                </button>
              </div>
            </div>
          ))}
          {backups.length === 0 && (
            <div className="rounded-xl border border-line-soft bg-canvas/50 px-4 py-8 text-center text-xs text-muted">
              {t.backupsEmpty}
            </div>
          )}
        </div>
      </div>
    </div>
  );
}
