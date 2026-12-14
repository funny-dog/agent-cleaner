import { useEffect, useState } from 'react';
import { EyeOff, Plus, Save, Shield, SlidersHorizontal, X } from 'lucide-react';
import type { CleanerConfig_Serialize, Language } from '../../../bindings';
import { agentLabel, KNOWN_AGENT_OPTIONS } from '../../../utils/format';
import type { Dict } from '../../../utils/i18n';

export interface SettingsTabProps {
  t: Dict;
  busy: boolean;
  config: CleanerConfig_Serialize | null;
  onSaveConfig: (next: CleanerConfig_Serialize) => void;
  onIgnorePath: (pattern: string) => void;
  onUnignorePath: (pattern: string) => void;
  onIgnoreAgent: (agent: string) => void;
  onUnignoreAgent: (agent: string) => void;
}

const MAX_U32 = 4_294_967_295;

function toNonNegInt(val: string, fallback: number, max = MAX_U32): number {
  const n = Number(val);
  return Number.isFinite(n) && n >= 0 ? Math.min(max, Math.floor(n)) : fallback;
}

export function SettingsTab({
  t,
  busy,
  config,
  onSaveConfig,
  onIgnorePath,
  onUnignorePath,
  onIgnoreAgent,
  onUnignoreAgent,
}: SettingsTabProps) {
  const [exemptHours, setExemptHours] = useState<number>(config?.exempt_hours ?? 24);
  const [coldDays, setColdDays] = useState<number>(config?.cold_threshold_days ?? 14);
  const [trashMaxAgeDays, setTrashMaxAgeDays] = useState<number>(config?.trash_max_age_days ?? 30);
  const [trashMaxSizeMb, setTrashMaxSizeMb] = useState<number>(config?.trash_max_size_mb ?? 5120);
  const [backupMaxCount, setBackupMaxCount] = useState<number>(config?.backup_max_count ?? 30);
  const [autoPruneTrash, setAutoPruneTrash] = useState<boolean>(config?.auto_prune_trash ?? true);
  const [configLang, setConfigLang] = useState<Language>(config?.lang ?? 'zh');
  const [newPath, setNewPath] = useState<string>('');
  const [newAgent, setNewAgent] = useState<string>('');

  useEffect(() => {
    if (!config) return;
    setExemptHours(config.exempt_hours);
    setColdDays(config.cold_threshold_days);
    setTrashMaxAgeDays(config.trash_max_age_days);
    setTrashMaxSizeMb(config.trash_max_size_mb ?? 5120);
    setBackupMaxCount(config.backup_max_count);
    setAutoPruneTrash(config.auto_prune_trash);
    setConfigLang(config.lang);
  }, [config]);

  const ignoredPaths = config?.ignored_paths ?? [];
  const ignoredAgents = config?.ignored_agents ?? [];

  const handleSave = () => {
    onSaveConfig({
      exempt_hours: exemptHours,
      cold_threshold_days: coldDays,
      lang: configLang,
      ignored_agents: ignoredAgents,
      ignored_paths: ignoredPaths,
      trash_max_age_days: trashMaxAgeDays,
      trash_max_size_mb: trashMaxSizeMb,
      auto_prune_trash: autoPruneTrash,
      backup_max_count: backupMaxCount,
    });
  };

  const handleAddPath = () => {
    const trimmed = newPath.trim();
    if (!trimmed || busy) return;
    setNewPath('');
    onIgnorePath(trimmed);
  };

  const handleAddAgent = () => {
    const trimmed = newAgent.trim();
    if (!trimmed || busy) return;
    setNewAgent('');
    onIgnoreAgent(trimmed);
  };

  return (
    <div className="space-y-5">
      {/* Global Policy Card */}
      <div className="panel p-6">
        <div className="flex items-center gap-2">
          <SlidersHorizontal className="h-4 w-4 text-accent" />
          <h2 className="font-display text-2xl font-medium tracking-[-0.02em]">
            {t.settingsTitle}
          </h2>
        </div>
        <p className="mt-1.5 max-w-3xl text-xs leading-relaxed text-muted">{t.settingsDesc}</p>

        <div className="mt-5 grid grid-cols-1 gap-4 sm:grid-cols-2 lg:grid-cols-3">
          <label className="flex flex-col gap-1.5 text-xs">
            <span className="font-medium text-body">{t.exemptHoursLabel}</span>
            <div className="field">
              <input
                type="number"
                min={0}
                value={exemptHours}
                disabled={busy}
                onChange={(e) => setExemptHours(toNonNegInt(e.target.value, 0))}
                className="w-full tabular-nums"
              />
            </div>
          </label>

          <label className="flex flex-col gap-1.5 text-xs">
            <span className="font-medium text-body">{t.coldDaysLabel}</span>
            <div className="field">
              <input
                type="number"
                min={0}
                value={coldDays}
                disabled={busy}
                onChange={(e) => setColdDays(toNonNegInt(e.target.value, 0))}
                className="w-full tabular-nums"
              />
            </div>
          </label>

          <label className="flex flex-col gap-1.5 text-xs">
            <span className="font-medium text-body">{t.trashMaxAgeLabel}</span>
            <div className="field">
              <input
                type="number"
                min={0}
                value={trashMaxAgeDays}
                disabled={busy}
                onChange={(e) => setTrashMaxAgeDays(toNonNegInt(e.target.value, 0))}
                className="w-full tabular-nums"
              />
            </div>
          </label>

          <label className="flex flex-col gap-1.5 text-xs">
            <span className="font-medium text-body">{t.trashMaxSizeLabel}</span>
            <div className="field">
              <input
                type="number"
                min={0}
                value={trashMaxSizeMb}
                disabled={busy}
                onChange={(e) => setTrashMaxSizeMb(toNonNegInt(e.target.value, 0))}
                className="w-full tabular-nums"
              />
            </div>
          </label>

          <label className="flex flex-col gap-1.5 text-xs">
            <span className="font-medium text-body">{t.backupMaxCountLabel}</span>
            <div className="field">
              <input
                type="number"
                min={0}
                value={backupMaxCount}
                disabled={busy}
                onChange={(e) => setBackupMaxCount(toNonNegInt(e.target.value, 0))}
                className="w-full tabular-nums"
              />
            </div>
          </label>

          <label className="flex flex-col gap-1.5 text-xs">
            <span className="font-medium text-body">{t.defaultLangLabel}</span>
            <div className="field">
              <select
                value={configLang}
                disabled={busy}
                onChange={(e) => setConfigLang(e.target.value === 'en' ? 'en' : 'zh')}
                className="w-full font-medium"
              >
                <option value="zh">中文 (zh)</option>
                <option value="en">English (en)</option>
              </select>
            </div>
          </label>
        </div>

        <div className="mt-5 flex flex-wrap items-center justify-between gap-4 border-t border-line-soft pt-4">
          <label className="inline-flex cursor-pointer items-center gap-2.5 text-xs text-body">
            <input
              type="checkbox"
              checked={autoPruneTrash}
              disabled={busy}
              onChange={(e) => setAutoPruneTrash(e.target.checked)}
              className="checkbox"
            />
            <span>{t.autoPruneLabel}</span>
          </label>

          <button type="button" onClick={handleSave} disabled={busy} className="btn btn-primary">
            <Save className="h-3.5 w-3.5" />
            <span>{t.saveSettings}</span>
          </button>
        </div>
      </div>

      {/* Ignored Paths Whitelist */}
      <div className="panel p-6">
        <div className="flex items-center gap-2">
          <Shield className="h-4 w-4 text-accent" />
          <h3 className="font-display text-xl font-medium tracking-[-0.01em]">
            {t.ignoredPathsTitle(ignoredPaths.length)}
          </h3>
        </div>
        <p className="mt-1 text-xs text-muted">{t.ignoredPathsDesc}</p>

        <div className="mt-4 flex flex-wrap gap-2">
          <div className="field min-w-[240px] flex-1">
            <input
              type="text"
              value={newPath}
              disabled={busy}
              onChange={(e) => setNewPath(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === 'Enter') handleAddPath();
              }}
              placeholder={t.ignoredPathPlaceholder}
              className="w-full font-mono text-xs"
            />
          </div>
          <button
            type="button"
            disabled={busy || !newPath.trim()}
            onClick={handleAddPath}
            className="btn btn-secondary"
          >
            <Plus className="h-3.5 w-3.5" />
            <span>{t.addIgnore}</span>
          </button>
        </div>

        <div className="mt-4 space-y-2">
          {ignoredPaths.map((pat) => (
            <div
              key={pat}
              className="flex items-center justify-between gap-3 rounded-xl border border-line bg-canvas/70 px-3.5 py-2.5 text-xs"
            >
              <span className="break-all font-mono text-ink">{pat}</span>
              <button
                type="button"
                disabled={busy}
                onClick={() => onUnignorePath(pat)}
                className="btn btn-ghost min-h-7 shrink-0 px-2.5 py-1 text-[11px]"
              >
                {t.remove}
              </button>
            </div>
          ))}
          {ignoredPaths.length === 0 && (
            <p className="text-xs text-muted">{t.noIgnoredPaths}</p>
          )}
        </div>
      </div>

      {/* Ignored Agents */}
      <div className="panel p-6">
        <div className="flex items-center gap-2">
          <EyeOff className="h-4 w-4 text-accent" />
          <h3 className="font-display text-xl font-medium tracking-[-0.01em]">
            {t.ignoredAgentsTitle(ignoredAgents.length)}
          </h3>
        </div>
        <p className="mt-1 text-xs text-muted">{t.ignoredAgentsDesc}</p>

        <div className="mt-4 flex flex-wrap gap-2">
          <div className="field">
            <select
              value=""
              disabled={busy}
              onChange={(e) => {
                const ag = e.target.value.trim();
                if (ag) onIgnoreAgent(ag);
              }}
              className="text-xs font-medium"
            >
              <option value="">+ {t.ignoredAgentPlaceholder}</option>
              {KNOWN_AGENT_OPTIONS.filter((a) => !ignoredAgents.includes(a)).map((ag) => (
                <option key={ag} value={ag}>
                  {agentLabel(ag)} ({ag})
                </option>
              ))}
            </select>
          </div>

          <div className="field min-w-[180px] flex-1">
            <input
              type="text"
              value={newAgent}
              disabled={busy}
              onChange={(e) => setNewAgent(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === 'Enter') handleAddAgent();
              }}
              placeholder={t.ignoredAgentPlaceholder}
              className="w-full font-mono text-xs"
            />
          </div>

          <button
            type="button"
            disabled={busy || !newAgent.trim()}
            onClick={handleAddAgent}
            className="btn btn-secondary"
          >
            <Plus className="h-3.5 w-3.5" />
            <span>{t.addIgnore}</span>
          </button>
        </div>

        <div className="mt-4">
          {ignoredAgents.length === 0 ? (
            <p className="text-xs text-muted">{t.noIgnoredAgents}</p>
          ) : (
            <div className="flex flex-wrap gap-2">
              {ignoredAgents.map((ag) => (
                <span
                  key={ag}
                  className="inline-flex items-center gap-1.5 rounded-full border border-line bg-canvas px-3 py-1 text-xs font-medium text-body"
                >
                  <span>
                    {agentLabel(ag)} ({ag})
                  </span>
                  <button
                    type="button"
                    disabled={busy}
                    onClick={() => onUnignoreAgent(ag)}
                    aria-label={`${t.remove} ${ag}`}
                    className="rounded-full p-0.5 text-muted hover:bg-line-soft hover:text-ink"
                  >
                    <X className="h-3 w-3" />
                  </button>
                </span>
              ))}
            </div>
          )}
        </div>
      </div>
    </div>
  );
}
