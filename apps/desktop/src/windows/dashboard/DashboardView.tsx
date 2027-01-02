import { useEffect, useMemo, useRef, useState } from 'react';
import { listen } from '@tauri-apps/api/event';
import {
  Activity,
  ArchiveRestore,
  Cpu,
  Globe,
  HardDrive,
  HeartPulse,
  RefreshCw,
  ShieldAlert,
  SlidersHorizontal,
  Sparkles,
  Trash2,
  Wrench,
  X,
} from 'lucide-react';
import {
  commands,
  type ActiveAgentProgress,
  type BackupEntry,
  type CleanerConfig_Serialize,
  type DiskSpace,
  type OverviewReport_Serialize,
  type ScanItem,
  type ScanResult,
  type ScanStreamEvent,
  type TrashManifest,
} from '../../bindings';
import { agentLabel, formatBytes, formatTimeAgo, isDiskLow } from '../../utils/format';
import {
  DICT,
  LANG_STORAGE_KEY,
  readExplicitStoredLang,
  readStoredLang,
  writeStoredLang,
  type Lang,
} from '../../utils/i18n';
import { CleanupTab } from './tabs/CleanupTab';
import { DoctorTab } from './tabs/DoctorTab';
import { McpTab } from './tabs/McpTab';
import { SettingsTab } from './tabs/SettingsTab';
import { TrashTab } from './tabs/TrashTab';

type Tab = 'cleanup' | 'mcp' | 'doctor' | 'trash' | 'settings';

const PRESET_HOURS = [0, 12, 24, 48, 168];
const STREAM_MERGE_WINDOW_MS = 140;
const STREAMING_SORT_LIMIT = 500;
const SETTLE_HOLD_MS = 450;
const SETTLE_FADE_MS = 280;

interface StreamDisplayState {
  agents: ScanResult[];
  activeAgents: ActiveAgentProgress[];
  completed: number;
  total: number;
  accumulatedDiskBytes: number;
  accumulatedReclaimableBytes: number;
  accumulatedRecommendedBytes: number;
  latestBatchIds: Set<string>;
}

const EMPTY_STREAM_STATE: StreamDisplayState = {
  agents: [],
  activeAgents: [],
  completed: 0,
  total: 0,
  accumulatedDiskBytes: 0,
  accumulatedReclaimableBytes: 0,
  accumulatedRecommendedBytes: 0,
  latestBatchIds: new Set(),
};

function prefersReducedMotion(): boolean {
  try {
    return window.matchMedia('(prefers-reduced-motion: reduce)').matches;
  } catch {
    return false;
  }
}

export function DashboardView() {
  const [lang, setLang] = useState<Lang>(readStoredLang);
  const [tab, setTab] = useState<Tab>('cleanup');
  const [overview, setOverview] = useState<OverviewReport_Serialize | null>(null);
  const [config, setConfig] = useState<CleanerConfig_Serialize | null>(null);
  const [backups, setBackups] = useState<BackupEntry[]>([]);
  const [trashBatches, setTrashBatches] = useState<TrashManifest[]>([]);
  const [streamState, setStreamState] = useState<StreamDisplayState>(EMPTY_STREAM_STATE);
  const [settlingIds, setSettlingIds] = useState<Set<string>>(new Set());
  const [settlingFading, setSettlingFading] = useState<boolean>(false);
  const [selectedAgent, setSelectedAgent] = useState<string>('all');
  const [recFilter, setRecFilter] = useState<'all' | 'recommended' | 'optional' | 'exempt'>('all');
  const [searchQuery, setSearchQuery] = useState<string>('');
  const [selectedIds, setSelectedIds] = useState<Set<string>>(new Set());
  const [exemptHours, setExemptHours] = useState<number>(24);
  const [disk, setDisk] = useState<DiskSpace | null>(null);
  const [loading, setLoading] = useState<boolean>(true);
  const [busy, setBusy] = useState<boolean>(false);
  const [confirmPermanent, setConfirmPermanent] = useState<boolean>(false);
  const [, setTimeTick] = useState<number>(0);
  const [banner, setBanner] = useState<{ kind: 'info' | 'success' | 'error'; text: string } | null>(
    null,
  );
  const loadingRef = useRef(true);
  const prevConfigLangRef = useRef<Lang | null>(null);

  // Consumer-side 140ms coalescing buffer & Stage 3 settle timers (zero 30fps loops)
  const streamBufRef = useRef({
    scanId: -1,
    highestSeq: 0,
    agentsMap: new Map<string, ScanResult>(),
    activeAgents: [] as ActiveAgentProgress[],
    completed: 0,
    total: 0,
    accumulatedDiskBytes: 0,
    accumulatedReclaimableBytes: 0,
    accumulatedRecommendedBytes: 0,
    pendingBatchIds: new Set<string>(),
    lastFlushedBatchIds: new Set<string>(),
    hasEmittedFirstBatch: false,
    hadStreamedData: false,
    flushTimer: null as number | null,
    settleHoldTimer: null as number | null,
    settleFadeTimer: null as number | null,
  });

  const clearSettleTimers = () => {
    const buf = streamBufRef.current;
    if (buf.settleHoldTimer !== null) {
      window.clearTimeout(buf.settleHoldTimer);
      buf.settleHoldTimer = null;
    }
    if (buf.settleFadeTimer !== null) {
      window.clearTimeout(buf.settleFadeTimer);
      buf.settleFadeTimer = null;
    }
  };

  const resetStreamBuffer = () => {
    const buf = streamBufRef.current;
    if (buf.flushTimer !== null) {
      window.clearTimeout(buf.flushTimer);
      buf.flushTimer = null;
    }
    clearSettleTimers();
    buf.agentsMap.clear();
    buf.activeAgents = [];
    buf.completed = 0;
    buf.total = 0;
    buf.accumulatedDiskBytes = 0;
    buf.accumulatedReclaimableBytes = 0;
    buf.accumulatedRecommendedBytes = 0;
    buf.pendingBatchIds.clear();
    buf.lastFlushedBatchIds.clear();
    buf.hasEmittedFirstBatch = false;
    buf.hadStreamedData = false;
    setStreamState(EMPTY_STREAM_STATE);
    setSettlingIds(new Set());
    setSettlingFading(false);
  };

  const flushStreamBuffer = () => {
    const buf = streamBufRef.current;
    if (buf.flushTimer !== null) {
      window.clearTimeout(buf.flushTimer);
      buf.flushTimer = null;
    }
    const batchIds = new Set(buf.pendingBatchIds);
    buf.pendingBatchIds.clear();
    if (batchIds.size > 0) {
      buf.lastFlushedBatchIds = batchIds;
    }
    const agents = [...buf.agentsMap.values()];
    if (agents.length > 0 || buf.activeAgents.some((a) => (a.partialBytes ?? 0) > 0)) {
      buf.hadStreamedData = true;
    }
    setStreamState({
      agents,
      activeAgents: [...buf.activeAgents],
      completed: buf.completed,
      total: buf.total,
      accumulatedDiskBytes: buf.accumulatedDiskBytes,
      accumulatedReclaimableBytes: buf.accumulatedReclaimableBytes,
      accumulatedRecommendedBytes: buf.accumulatedRecommendedBytes,
      latestBatchIds: batchIds.size > 0 ? batchIds : new Set(buf.lastFlushedBatchIds),
    });
  };

  const triggerFinalSettleHighlight = (finalBatchIds: Set<string>) => {
    clearSettleTimers();
    if (finalBatchIds.size === 0 || prefersReducedMotion()) {
      setSettlingIds(new Set());
      setSettlingFading(false);
      return;
    }
    setSettlingIds(new Set(finalBatchIds));
    setSettlingFading(false);
    const buf = streamBufRef.current;
    buf.settleHoldTimer = window.setTimeout(() => {
      buf.settleHoldTimer = null;
      setSettlingFading(true);
      buf.settleFadeTimer = window.setTimeout(() => {
        buf.settleFadeTimer = null;
        setSettlingIds(new Set());
        setSettlingFading(false);
      }, SETTLE_FADE_MS);
    }, SETTLE_HOLD_MS);
  };

  const handleStreamEvent = (ev: ScanStreamEvent) => {
    const buf = streamBufRef.current;
    const evScanId = ev.scanId ?? 0;
    const evSeq = ev.sequence ?? 0;

    if (ev.phase === 'started') {
      if (evScanId < buf.scanId) return;
      if (buf.flushTimer !== null) {
        window.clearTimeout(buf.flushTimer);
        buf.flushTimer = null;
      }
      clearSettleTimers();
      buf.scanId = evScanId;
      buf.highestSeq = evSeq;
      buf.agentsMap.clear();
      buf.activeAgents = [...ev.activeAgents];
      buf.completed = ev.completed;
      buf.total = ev.total;
      buf.accumulatedDiskBytes = 0;
      buf.accumulatedReclaimableBytes = 0;
      buf.accumulatedRecommendedBytes = 0;
      buf.pendingBatchIds.clear();
      buf.lastFlushedBatchIds.clear();
      buf.hasEmittedFirstBatch = false;
      buf.hadStreamedData = false;
      setSettlingIds(new Set());
      setSettlingFading(false);
      return;
    }

    if (evScanId < buf.scanId) return;
    if (evScanId === buf.scanId && evSeq <= buf.highestSeq) return;
    if (evScanId > buf.scanId) {
      buf.scanId = evScanId;
      buf.agentsMap.clear();
      buf.pendingBatchIds.clear();
      buf.lastFlushedBatchIds.clear();
      buf.hasEmittedFirstBatch = false;
      buf.hadStreamedData = false;
    }
    buf.highestSeq = evSeq;

    for (const res of ev.completedAgents) {
      buf.agentsMap.set(res.agent, res);
      for (const it of res.items) {
        buf.pendingBatchIds.add(it.id);
      }
    }
    buf.activeAgents = [...ev.activeAgents];
    buf.completed = ev.completed;
    buf.total = ev.total;
    buf.accumulatedDiskBytes = Math.max(buf.accumulatedDiskBytes, ev.accumulatedDiskBytes ?? 0);
    buf.accumulatedReclaimableBytes = ev.accumulatedReclaimableBytes ?? buf.accumulatedReclaimableBytes;
    buf.accumulatedRecommendedBytes = ev.accumulatedRecommendedBytes ?? buf.accumulatedRecommendedBytes;

    if (ev.phase === 'finished') {
      if (buf.flushTimer !== null) {
        window.clearTimeout(buf.flushTimer);
        buf.flushTimer = null;
      }
      // Capture trailing un-flushed items (or latest flushed batch) for Stage 3 natural settle
      if (buf.hadStreamedData) {
        const trailing =
          buf.pendingBatchIds.size > 0
            ? new Set(buf.pendingBatchIds)
            : new Set(buf.lastFlushedBatchIds);
        buf.pendingBatchIds.clear();
        buf.lastFlushedBatchIds = trailing;
      } else {
        buf.pendingBatchIds.clear();
        buf.lastFlushedBatchIds.clear();
      }
      return;
    }

    const hasMeaningfulUpdate =
      ev.completedAgents.length > 0 || ev.activeAgents.some((a) => (a.partialBytes ?? 0) > 0);
    if (!buf.hasEmittedFirstBatch && hasMeaningfulUpdate) {
      buf.hasEmittedFirstBatch = true;
      flushStreamBuffer();
      return;
    }
    if (buf.flushTimer === null && hasMeaningfulUpdate) {
      buf.flushTimer = window.setTimeout(flushStreamBuffer, STREAM_MERGE_WINDOW_MS);
    }
  };

  const t = DICT[lang];

  const collectItemIds = (report: OverviewReport_Serialize): Set<string> => {
    const ids = new Set<string>();
    for (const agent of report.agents) {
      for (const item of agent.items) {
        ids.add(item.id);
      }
    }
    return ids;
  };

  const refreshAuxiliary = async () => {
    const [trRes, bakRes, cfgRes] = await Promise.all([
      commands.listTrash(),
      commands.listBackups(),
      commands.getConfig(),
    ]);
    if (trRes.status === 'ok') setTrashBatches(trRes.data);
    if (bakRes.status === 'ok') setBackups(bakRes.data);
    if (cfgRes.status === 'ok') setConfig(cfgRes.data);
  };

  const refreshAll = async (
    hours = exemptHours,
    curLang = lang,
    preserveSelection = false,
    force = false,
    preserveProgress = false,
  ) => {
    loadingRef.current = true;
    setLoading(true);
    if (!preserveProgress) {
      resetStreamBuffer();
    }
    try {
      void commands.getDiskSpace().then((r) => r.status === 'ok' && setDisk(r.data));
      const [ovRes, trRes, bakRes, cfgRes] = await Promise.all([
        commands.getOverview({ exemptHours: hours, agentFilter: null, lang: curLang }, force),
        commands.listTrash(),
        commands.listBackups(),
        commands.getConfig(),
      ]);

      if (cfgRes.status === 'ok') {
        setConfig(cfgRes.data);
      }
      if (bakRes.status === 'ok') {
        setBackups(bakRes.data);
      }
      if (trRes.status === 'ok') {
        setTrashBatches(trRes.data);
      }

      if (ovRes.status === 'ok') {
        const buf = streamBufRef.current;
        const hadStreamed = buf.hadStreamedData;
        const finalSettleBatch = hadStreamed ? new Set(buf.lastFlushedBatchIds) : new Set<string>();
        setOverview(ovRes.data);
        setSelectedAgent((prev) =>
          prev === 'all' || ovRes.data.agents.some((a) => a.agent === prev) ? prev : 'all',
        );
        if (preserveSelection) {
          const validIds = collectItemIds(ovRes.data);
          setSelectedIds((prev) => new Set([...prev].filter((id) => validIds.has(id))));
        } else {
          const recIds = new Set<string>();
          for (const agent of ovRes.data.agents) {
            for (const item of agent.items) {
              if (item.recommendation === 'recommended') {
                recIds.add(item.id);
              }
            }
          }
          setSelectedIds(recIds);
        }
        // Only play Stage 3 settling highlight if scan genuinely streamed; never fake-animate cache hits!
        if (hadStreamed && finalSettleBatch.size > 0) {
          triggerFinalSettleHighlight(finalSettleBatch);
        }
      } else {
        setBanner({ kind: 'error', text: ovRes.error });
      }
    } finally {
      loadingRef.current = false;
      setLoading(false);
      if (streamBufRef.current.flushTimer !== null) {
        window.clearTimeout(streamBufRef.current.flushTimer);
        streamBufRef.current.flushTimer = null;
      }
      setStreamState(EMPTY_STREAM_STATE);
    }
  };

  useEffect(() => {
    let active = true;
    const init = async () => {
      const [cfgRes, streamRes] = await Promise.all([
        commands.getConfig(),
        commands.getScanStream(),
      ]);
      if (!active) return;
      const hasActiveStream = streamRes.status === 'ok' && streamRes.data !== null;
      if (hasActiveStream && streamRes.data) {
        handleStreamEvent(streamRes.data);
      }
      let initialHours = exemptHours;
      let initialLang = lang;
      if (cfgRes.status === 'ok') {
        setConfig(cfgRes.data);
        prevConfigLangRef.current = cfgRes.data.lang;
        initialHours = cfgRes.data.exempt_hours;
        setExemptHours(initialHours);
        if (readExplicitStoredLang() === null) {
          initialLang = cfgRes.data.lang;
          setLang(initialLang);
        }
      }
      void commands.setTrayLanguage(initialLang);
      await refreshAll(initialHours, initialLang, false, false, hasActiveStream);
    };
    void init();

    const timer = window.setInterval(() => setTimeTick((n) => n + 1), 60_000);
    const onStorage = (e: StorageEvent) => {
      if (e.key === LANG_STORAGE_KEY && (e.newValue === 'zh' || e.newValue === 'en')) {
        setLang(e.newValue);
      }
    };
    window.addEventListener('storage', onStorage);

    const unlistenOverview = listen<OverviewReport_Serialize>('cleaner://overview-updated', (e) => {
      setOverview(e.payload);
      setStreamState(EMPTY_STREAM_STATE);
      setSelectedAgent((prev) =>
        prev === 'all' || e.payload.agents.some((a) => a.agent === prev) ? prev : 'all',
      );
      const validIds = collectItemIds(e.payload);
      setSelectedIds((prev) => new Set([...prev].filter((id) => validIds.has(id))));
      if (!loadingRef.current) {
        void refreshAuxiliary();
      }
    });
    const unlistenStream = listen<ScanStreamEvent>('cleaner://scan-stream', (e) => {
      handleStreamEvent(e.payload);
    });
    const unlistenConfig = listen<CleanerConfig_Serialize>('cleaner://config-updated', (e) => {
      setConfig(e.payload);
      setExemptHours(e.payload.exempt_hours);
      if (prevConfigLangRef.current !== null && prevConfigLangRef.current !== e.payload.lang) {
        writeStoredLang(e.payload.lang);
        setLang(e.payload.lang);
      }
      prevConfigLangRef.current = e.payload.lang;
    });

    return () => {
      active = false;
      window.clearInterval(timer);
      if (streamBufRef.current.flushTimer !== null) {
        window.clearTimeout(streamBufRef.current.flushTimer);
      }
      clearSettleTimers();
      window.removeEventListener('storage', onStorage);
      void unlistenOverview.then((fn) => fn());
      void unlistenStream.then((fn) => fn());
      void unlistenConfig.then((fn) => fn());
    };
    // Mount-only: avoid rescanning when toggling display language.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  useEffect(() => {
    if (!confirmPermanent) return;
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === 'Escape') setConfirmPermanent(false);
    };
    window.addEventListener('keydown', onKeyDown);
    return () => window.removeEventListener('keydown', onKeyDown);
  }, [confirmPermanent]);

  const toggleLanguage = () => {
    const next: Lang = lang === 'zh' ? 'en' : 'zh';
    writeStoredLang(next);
    setLang(next);
    void commands.setTrayLanguage(next);
  };

  const hasStreamedData =
    loading &&
    (streamState.agents.length > 0 ||
      streamState.activeAgents.some((a) => (a.partialBytes ?? 0) > 0));
  const isStreaming = loading && hasStreamedData;
  const showSkeleton = loading && !hasStreamedData && !overview;

  const displayAgents = useMemo<ScanResult[]>(
    () => (isStreaming ? streamState.agents : (overview?.agents ?? [])),
    [isStreaming, streamState.agents, overview],
  );

  const rawItems = useMemo<ScanItem[]>(
    () => displayAgents.flatMap((a) => a.items),
    [displayAgents],
  );

  const highlightedItemIds = useMemo<ReadonlySet<string>>(
    () => (isStreaming ? streamState.latestBatchIds : settlingIds),
    [isStreaming, streamState.latestBatchIds, settlingIds],
  );

  const allItems = useMemo<ScanItem[]>(() => {
    const q = searchQuery.trim().toLowerCase();
    const filtered = rawItems
      .filter((i) => (selectedAgent === 'all' ? true : i.agent === selectedAgent))
      .filter((i) => (recFilter === 'all' ? true : i.recommendation === recFilter))
      .filter((i) =>
        q
          ? i.path.toLowerCase().includes(q) ||
            i.description.toLowerCase().includes(q) ||
            i.agent.toLowerCase().includes(q) ||
            i.recommendationReason.toLowerCase().includes(q)
          : true,
      );

    // Large-list protection (>500 items during streaming): avoid full-table re-sort on every
    // 140ms batch; surface newly settled items at the top and defer full sort until settled.
    if (isStreaming && filtered.length > STREAMING_SORT_LIMIT) {
      const recent: ScanItem[] = [];
      const rest: ScanItem[] = [];
      for (const item of filtered) {
        if (streamState.latestBatchIds.has(item.id)) recent.push(item);
        else rest.push(item);
      }
      recent.sort((a, b) => (b.sizeBytes ?? 0) - (a.sizeBytes ?? 0));
      return [...recent, ...rest];
    }

    const rank = (r: ScanItem['recommendation']) =>
      r === 'recommended' ? 0 : r === 'optional' ? 1 : 2;

    return [...filtered].sort(
      (a, b) =>
        rank(a.recommendation) - rank(b.recommendation) || (b.sizeBytes ?? 0) - (a.sizeBytes ?? 0),
    );
  }, [rawItems, selectedAgent, recFilter, searchQuery, isStreaming, streamState.latestBatchIds]);

  const selectedBytes = useMemo(
    () =>
      rawItems
        .filter((i) => selectedIds.has(i.id))
        .reduce((acc, i) => acc + (i.sizeBytes ?? 0), 0),
    [rawItems, selectedIds],
  );

  const toggleItem = (id: string) => {
    setSelectedIds((prev) => {
      const next = new Set(prev);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  };

  const handleClean = async (permanent = false) => {
    const ids = [...selectedIds];
    if (ids.length === 0) return;
    setBusy(true);
    setBanner(null);
    try {
      const res = await commands.clean({
        exemptHours,
        dryRun: false,
        agentFilter: null,
        selectedIds: ids,
        onlyRecommended: false,
        lang,
        permanent,
      });
      if (res.status === 'ok') {
        const errs = res.data.errors;
        const hasErr = errs.length > 0;
        const succeededIds = new Set<string>();
        for (const it of res.data.items) {
          const failed = errs.some((e) => e === it.path || e.startsWith(`${it.path}:`));
          if (!failed) succeededIds.add(it.id);
        }

        let nextTrashCount: number | null = null;
        if (!permanent) {
          const trRes = await commands.listTrash();
          if (trRes.status === 'ok') {
            setTrashBatches(trRes.data);
            nextTrashCount = trRes.data.length;
          }
        }

        if (succeededIds.size > 0) {
          setOverview((prev) => {
            if (!prev) return prev;
            let removedLocally = false;
            const nextAgents = prev.agents.map((ag) => {
              let removedBytes = 0;
              const remaining = ag.items.filter((it) => {
                if (succeededIds.has(it.id)) {
                  removedBytes += it.sizeBytes ?? 0;
                  return false;
                }
                return true;
              });
              if (remaining.length === ag.items.length) return ag;
              removedLocally = true;
              return {
                ...ag,
                items: remaining,
                totalBytes: Math.max(0, (ag.totalBytes ?? 0) - removedBytes),
                diskUsageBytes: Math.max(0, (ag.diskUsageBytes ?? 0) - removedBytes),
              };
            });
            const totalDiskUsageBytes = nextAgents.reduce((s, a) => s + (a.diskUsageBytes ?? 0), 0);
            const totalReclaimableBytes = nextAgents.reduce((s, a) => s + (a.totalBytes ?? 0), 0);
            const recommendedBytes = nextAgents
              .flatMap((a) => a.items)
              .filter((i) => i.recommendation === 'recommended')
              .reduce((s, i) => s + (i.sizeBytes ?? 0), 0);
            return {
              ...prev,
              agents: nextAgents,
              summary: {
                ...prev.summary,
                totalDiskUsageBytes,
                totalReclaimableBytes,
                recommendedBytes,
                trashBatchCount:
                  nextTrashCount ??
                  prev.summary.trashBatchCount +
                    (removedLocally && !permanent && res.data.batchId ? 1 : 0),
              },
            };
          });
          setSelectedIds((prev) => {
            const next = new Set(prev);
            for (const id of succeededIds) next.delete(id);
            return next;
          });
        }

        void commands.getDiskSpace().then((r) => r.status === 'ok' && setDisk(r.data));

        setBanner({
          kind: hasErr && res.data.cleanedCount === 0 ? 'error' : hasErr ? 'info' : 'success',
          text: permanent
            ? lang === 'zh'
              ? `已彻底删除 ${res.data.cleanedCount} 项（释放 ${formatBytes(res.data.freedBytes)}）${hasErr ? `（${errs.length} 项失败：${errs[0]}）` : ''}`
              : `Permanently deleted ${res.data.cleanedCount} item(s) (${formatBytes(res.data.freedBytes)})${hasErr ? ` (${errs.length} failed: ${errs[0]})` : ''}`
            : lang === 'zh'
              ? `已移入回收站 ${res.data.cleanedCount} 项（释放 ${formatBytes(res.data.freedBytes)}），回滚批次：${res.data.batchId ?? 'N/A'}${hasErr ? `（${errs.length} 项失败：${errs[0]}）` : ''}`
              : `Moved ${res.data.cleanedCount} item(s) to trash (${formatBytes(res.data.freedBytes)}), batchId: ${res.data.batchId ?? 'N/A'}${hasErr ? ` (${errs.length} failed: ${errs[0]})` : ''}`,
        });
      } else {
        setBanner({ kind: 'error', text: res.error });
      }
    } finally {
      setBusy(false);
    }
  };

  const handleDoctorFix = async (issueIds: string[] | null = null) => {
    setBusy(true);
    try {
      const res = await commands.fixDoctors(issueIds);
      if (res.status === 'ok') {
        const reports = res.data.reports;
        const issueCount = reports.reduce((s, d) => s + d.issues.length, 0);
        setOverview((prev) =>
          prev
            ? {
                ...prev,
                doctors: reports,
                summary: { ...prev.summary, doctorIssueCount: issueCount },
              }
            : prev,
        );
        const bakRes = await commands.listBackups();
        if (bakRes.status === 'ok') setBackups(bakRes.data);
        setBanner({
          kind: 'success',
          text:
            lang === 'zh'
              ? `配置修复完成：共修复 ${res.data.fixedCount} 个问题，已自动备份 ${res.data.backupPaths.length} 份原配置`
              : `Config heal complete: fixed ${res.data.fixedCount} issue(s), backed up ${res.data.backupPaths.length} file(s)`,
        });
      } else {
        setBanner({ kind: 'error', text: res.error });
      }
    } finally {
      setBusy(false);
    }
  };

  const handleRestoreBackup = async (backupId: string) => {
    setBusy(true);
    try {
      const res = await commands.restoreBackup(backupId);
      if (res.status === 'ok') {
        setBanner({
          kind: 'success',
          text:
            lang === 'zh'
              ? `已回滚配置至 ${res.data.originalPath}`
              : `Rolled back config to ${res.data.originalPath}`,
        });
        await refreshAll(exemptHours, lang, true, true);
      } else {
        setBanner({ kind: 'error', text: res.error });
      }
    } finally {
      setBusy(false);
    }
  };

  const handleDeleteBackup = async (backupId: string) => {
    setBusy(true);
    try {
      const res = await commands.deleteBackup(backupId);
      if (res.status === 'ok') {
        setBackups((prev) => prev.filter((b) => b.id !== backupId));
        setBanner({
          kind: 'info',
          text:
            lang === 'zh'
              ? `已删除配置备份 ${backupId.slice(0, 8)}`
              : `Deleted config backup ${backupId.slice(0, 8)}`,
        });
      } else {
        setBanner({ kind: 'error', text: res.error });
      }
    } finally {
      setBusy(false);
    }
  };

  const handlePruneBackups = async () => {
    setBusy(true);
    try {
      const res = await commands.pruneBackups(null);
      if (res.status === 'ok') {
        const bakRes = await commands.listBackups();
        if (bakRes.status === 'ok') setBackups(bakRes.data);
        setBanner({
          kind: 'info',
          text:
            lang === 'zh'
              ? `旧备份清理完成：共移除 ${res.data.prunedCount} 份（释放 ${formatBytes(res.data.freedBytes)}）`
              : `Pruned ${res.data.prunedCount} old backup(s) (${formatBytes(res.data.freedBytes)})`,
        });
      } else {
        setBanner({ kind: 'error', text: res.error });
      }
    } finally {
      setBusy(false);
    }
  };

  const handleKillOrphan = async (pid: number) => {
    setBusy(true);
    try {
      const res = await commands.killOrphanMcp(pid);
      if (res.status === 'ok') {
        if (res.data.success) {
          setOverview((prev) => {
            if (!prev) return prev;
            const remaining = prev.mcp.orphanProcesses.filter((p) => p.pid !== pid);
            return {
              ...prev,
              mcp: { ...prev.mcp, orphanProcesses: remaining },
              summary: { ...prev.summary, orphanMcpCount: remaining.length },
            };
          });
        }
        setBanner({
          kind: res.data.success ? 'success' : 'error',
          text:
            lang === 'zh'
              ? `进程 PID ${pid} 处理结果：${res.data.method} (${res.data.success ? '已终止' : '仍存活'})`
              : `PID ${pid}: ${res.data.method} (${res.data.success ? 'terminated' : 'still alive'})`,
        });
      } else {
        setBanner({ kind: 'error', text: res.error });
      }
    } finally {
      setBusy(false);
    }
  };

  const handleKillAllOrphans = async () => {
    const procs = overview?.mcp.orphanProcesses ?? [];
    if (procs.length === 0) return;
    setBusy(true);
    try {
      let killed = 0;
      const killedPids = new Set<number>();
      for (const proc of procs) {
        const res = await commands.killOrphanMcp(proc.pid);
        if (res.status === 'ok' && res.data.success) {
          killed += 1;
          killedPids.add(proc.pid);
        }
      }
      if (killedPids.size > 0) {
        setOverview((prev) => {
          if (!prev) return prev;
          const remaining = prev.mcp.orphanProcesses.filter((p) => !killedPids.has(p.pid));
          return {
            ...prev,
            mcp: { ...prev.mcp, orphanProcesses: remaining },
            summary: { ...prev.summary, orphanMcpCount: remaining.length },
          };
        });
      }
      setBanner({
        kind: killed === procs.length ? 'success' : 'info',
        text:
          lang === 'zh'
            ? `已终止 ${killed}/${procs.length} 个孤儿 MCP 进程`
            : `Terminated ${killed}/${procs.length} orphan MCP process(es)`,
      });
    } finally {
      setBusy(false);
    }
  };

  const handleRestoreBatch = async (batchId: string) => {
    setBusy(true);
    try {
      const res = await commands.restoreTrashBatch(batchId);
      if (res.status === 'ok') {
        setBanner({
          kind: res.data.failed.length ? 'info' : 'success',
          text:
            lang === 'zh'
              ? `已从批次 ${batchId.slice(0, 8)} 还原 ${res.data.restored} 项${
                  res.data.failed.length
                    ? `（${res.data.failed.length} 项失败：${res.data.failed[0]}）`
                    : ''
                }`
              : `Restored ${res.data.restored} item(s) from ${batchId.slice(0, 8)}${
                  res.data.failed.length
                    ? ` (${res.data.failed.length} failed: ${res.data.failed[0]})`
                    : ''
                }`,
        });
        if (res.data.restored > 0) {
          await refreshAll(exemptHours, lang, false, true);
        } else {
          const trRes = await commands.listTrash();
          if (trRes.status === 'ok') setTrashBatches(trRes.data);
        }
      } else {
        setBanner({ kind: 'error', text: res.error });
      }
    } finally {
      setBusy(false);
    }
  };

  const handlePurgeBatch = async (batchId: string) => {
    setBusy(true);
    try {
      const res = await commands.purgeTrashBatch(batchId);
      if (res.status === 'ok') {
        setTrashBatches((prev) => {
          const next = prev.filter((b) => b.batchId !== batchId);
          setOverview((ov) =>
            ov ? { ...ov, summary: { ...ov.summary, trashBatchCount: next.length } } : ov,
          );
          return next;
        });
        setBanner({
          kind: 'info',
          text:
            lang === 'zh'
              ? `已永久清除批次 ${batchId.slice(0, 8)}`
              : `Purged batch ${batchId.slice(0, 8)}`,
        });
      } else {
        setBanner({ kind: 'error', text: res.error });
      }
    } finally {
      setBusy(false);
    }
  };

  const handlePurgeAll = async () => {
    setBusy(true);
    try {
      const res = await commands.purgeAllTrash();
      if (res.status === 'ok') {
        setTrashBatches([]);
        setOverview((ov) =>
          ov ? { ...ov, summary: { ...ov.summary, trashBatchCount: 0 } } : ov,
        );
        setBanner({
          kind: 'info',
          text:
            lang === 'zh'
              ? `已清空全部 ${res.data} 个回收站批次`
              : `Purged all ${res.data} trash batch(es)`,
        });
      } else {
        setBanner({ kind: 'error', text: res.error });
      }
    } finally {
      setBusy(false);
    }
  };

  const handlePruneTrash = async () => {
    setBusy(true);
    try {
      const res = await commands.pruneTrash(null, null);
      if (res.status === 'ok') {
        const trRes = await commands.listTrash();
        if (trRes.status === 'ok') {
          setTrashBatches(trRes.data);
          setOverview((ov) =>
            ov ? { ...ov, summary: { ...ov.summary, trashBatchCount: trRes.data.length } } : ov,
          );
        }
        setBanner({
          kind: 'info',
          text:
            lang === 'zh'
              ? `回收站淘汰完成：共清理 ${res.data.prunedBatches} 个批次（释放 ${formatBytes(res.data.freedBytes)}）`
              : `Pruned ${res.data.prunedBatches} trash batch(es) (${formatBytes(res.data.freedBytes)})`,
        });
      } else {
        setBanner({ kind: 'error', text: res.error });
      }
    } finally {
      setBusy(false);
    }
  };

  const handleSaveConfig = async (next: CleanerConfig_Serialize) => {
    setBusy(true);
    try {
      const prevConfigLang = config?.lang ?? prevConfigLangRef.current;
      const res = await commands.saveConfig(next);
      if (res.status === 'ok') {
        setConfig(res.data);
        setExemptHours(res.data.exempt_hours);
        const configLangChanged = prevConfigLang !== null && prevConfigLang !== res.data.lang;
        const nextLang: Lang = configLangChanged ? res.data.lang : lang;
        prevConfigLangRef.current = res.data.lang;
        if (configLangChanged && res.data.lang !== lang) {
          writeStoredLang(res.data.lang);
          setLang(res.data.lang);
        }
        setBanner({
          kind: 'success',
          text:
            nextLang === 'zh'
              ? '策略配置已写入 ~/.agent-cleaner/config.toml 并重新扫描生效'
              : 'Settings saved to ~/.agent-cleaner/config.toml and rescanned',
        });
        await refreshAll(res.data.exempt_hours, nextLang, false, true);
      } else {
        setBanner({ kind: 'error', text: res.error });
      }
    } finally {
      setBusy(false);
    }
  };

  const handleIgnorePath = async (pattern: string) => {
    setBusy(true);
    try {
      const res = await commands.ignorePath(pattern);
      if (res.status === 'ok') {
        setConfig(res.data);
        setBanner({
          kind: 'success',
          text:
            lang === 'zh'
              ? `已将路径加入白名单：${pattern}`
              : `Added path to ignore list: ${pattern}`,
        });
        await refreshAll(exemptHours, lang, false, true);
      } else {
        setBanner({ kind: 'error', text: res.error });
      }
    } finally {
      setBusy(false);
    }
  };

  const handleUnignorePath = async (pattern: string) => {
    setBusy(true);
    try {
      const res = await commands.unignorePath(pattern);
      if (res.status === 'ok') {
        setConfig(res.data);
        setBanner({
          kind: 'info',
          text:
            lang === 'zh'
              ? `已从白名单移除路径：${pattern}`
              : `Removed path from ignore list: ${pattern}`,
        });
        await refreshAll(exemptHours, lang, false, true);
      } else {
        setBanner({ kind: 'error', text: res.error });
      }
    } finally {
      setBusy(false);
    }
  };

  const handleIgnoreAgent = async (agent: string) => {
    setBusy(true);
    try {
      const res = await commands.ignoreAgent(agent);
      if (res.status === 'ok') {
        setConfig(res.data);
        if (selectedAgent === agent) setSelectedAgent('all');
        setBanner({
          kind: 'success',
          text:
            lang === 'zh'
              ? `已忽略 Agent：${agentLabel(agent)}`
              : `Ignored agent: ${agentLabel(agent)}`,
        });
        await refreshAll(exemptHours, lang, false, true);
      } else {
        setBanner({ kind: 'error', text: res.error });
      }
    } finally {
      setBusy(false);
    }
  };

  const handleUnignoreAgent = async (agent: string) => {
    setBusy(true);
    try {
      const res = await commands.unignoreAgent(agent);
      if (res.status === 'ok') {
        setConfig(res.data);
        setBanner({
          kind: 'info',
          text:
            lang === 'zh'
              ? `已恢复扫描 Agent：${agentLabel(agent)}`
              : `Restored agent to scans: ${agentLabel(agent)}`,
        });
        await refreshAll(exemptHours, lang, false, true);
      } else {
        setBanner({ kind: 'error', text: res.error });
      }
    } finally {
      setBusy(false);
    }
  };

  const handleChangeExemptHours = async (hours: number) => {
    const prevHours = exemptHours;
    setExemptHours(hours);
    setBusy(true);
    try {
      let base = config;
      if (!base) {
        const cfgRes = await commands.getConfig();
        if (cfgRes.status === 'ok') base = cfgRes.data;
      }
      if (base) {
        const saved = await commands.saveConfig({
          ...base,
          exempt_hours: hours,
        });
        if (saved.status === 'ok') {
          setConfig(saved.data);
          setBanner({
            kind: 'info',
            text:
              hours === 0
                ? lang === 'zh'
                  ? '活跃保护已关闭（0h），并已同步写入 config.toml'
                  : 'Active guard disabled (0h) and synced to config.toml'
                : lang === 'zh'
                  ? `活跃保护窗口已更新为 ${hours} 小时，并同步写入 config.toml`
                  : `Active guard updated to ${hours}h and synced to config.toml`,
          });
        } else {
          setExemptHours(base.exempt_hours ?? prevHours);
          setBanner({ kind: 'error', text: saved.error });
          return;
        }
      }
      await refreshAll(hours, lang, false, true);
    } finally {
      setBusy(false);
    }
  };

  const handleRevealPath = async (targetPath: string) => {
    const res = await commands.revealInFileManager(targetPath);
    if (res.status === 'error') {
      setBanner({ kind: 'error', text: res.error });
    }
  };

  const summary = overview?.summary;
  const displayTotalDiskBytes = isStreaming
    ? streamState.accumulatedDiskBytes
    : (summary?.totalDiskUsageBytes ?? 0);
  const displayRecommendedBytes = isStreaming
    ? streamState.accumulatedRecommendedBytes
    : (summary?.recommendedBytes ?? 0);

  const diskBreakdownAgents = useMemo(() => {
    const list: ScanResult[] = [...displayAgents];
    if (isStreaming) {
      const existingIds = new Set(list.map((a) => a.agent));
      for (const act of streamState.activeAgents) {
        if (!existingIds.has(act.agent) && (act.partialBytes ?? 0) > 0) {
          list.push({
            agent: act.agent,
            items: [],
            totalBytes: 0,
            diskUsageBytes: act.partialBytes ?? 0,
            scannedAt: null,
          });
        }
      }
    }
    return list
      .filter((a) => (a.diskUsageBytes ?? 0) > 0)
      .sort(
        (a, b) =>
          (b.diskUsageBytes ?? 0) - (a.diskUsageBytes ?? 0) ||
          (b.totalBytes ?? 0) - (a.totalBytes ?? 0) ||
          a.agent.localeCompare(b.agent),
      );
  }, [displayAgents, isStreaming, streamState.activeAgents]);

  const recCount = rawItems.filter((i) => i.recommendation === 'recommended').length;
  const optCount = rawItems.filter((i) => i.recommendation === 'optional').length;
  const exemptCount = rawItems.filter((i) => i.recommendation === 'exempt').length;
  const mcpAttentionCount =
    (overview?.mcp.orphanProcesses.length ?? 0) + (overview?.mcp.conflicts?.length ?? 0);

  return (
    <div className="flex h-screen flex-col overflow-hidden bg-canvas text-ink">
      <header
        data-tauri-drag-region
        className="flex flex-wrap items-center justify-between gap-4 border-b border-line bg-surface/90 px-6 py-4 backdrop-blur select-none"
      >
        <div data-tauri-drag-region className="flex items-center gap-3">
          <div className="flex h-10 w-10 items-center justify-center rounded-[14px] bg-accent-soft text-accent ring-1 ring-accent/20">
            <Sparkles className="h-5 w-5" />
          </div>
          <div>
            <h1 className="font-display text-[22px] font-medium leading-none tracking-[-0.02em]">
              Agent Cleaner
            </h1>
            <p className="mt-1.5 text-xs text-muted">{t.subtitle}</p>
          </div>
        </div>

        <div className="flex flex-wrap items-center gap-2">
          <button
            type="button"
            onClick={toggleLanguage}
            className="btn btn-ghost"
            title={lang === 'zh' ? 'Switch to English' : '切换为中文'}
          >
            <Globe className="h-3.5 w-3.5 text-accent" />
            <span>{lang === 'zh' ? '中文 / EN' : 'EN / 中文'}</span>
          </button>

          <label className="field">
            <span>{t.guardLabel}</span>
            <select
              value={exemptHours}
              disabled={loading || busy}
              onChange={(e) => {
                const h = Number(e.target.value);
                void handleChangeExemptHours(h);
              }}
              className="font-medium text-accent-strong disabled:cursor-not-allowed disabled:opacity-50"
            >
              {!PRESET_HOURS.includes(exemptHours) && (
                <option value={exemptHours}>{t.customHours(exemptHours)}</option>
              )}
              <option value={0}>{t.guardOff}</option>
              <option value={12}>{t.h12}</option>
              <option value={24}>{t.h24}</option>
              <option value={48}>{t.h48}</option>
              <option value={168}>{t.d7}</option>
            </select>
          </label>

          {summary?.scannedAt && (
            <span className="px-1 text-[11px] whitespace-nowrap text-subtle tabular-nums">
              {t.lastScanned(formatTimeAgo(summary.scannedAt, lang))}
            </span>
          )}

          <button
            type="button"
            onClick={() => void refreshAll(exemptHours, lang, false, true)}
            disabled={loading || busy}
            className="btn btn-secondary"
          >
            <RefreshCw className={`h-3.5 w-3.5 ${loading ? 'animate-spin' : ''}`} />
            <span>{loading ? t.scanning : t.rescan}</span>
          </button>
        </div>
      </header>

      <div className="relative flex min-h-0 flex-1 flex-col">
        <div className="mx-auto grid w-full max-w-[1440px] grid-cols-2 gap-4 px-6 pt-5 lg:grid-cols-5">
          <div className="panel p-5">
            <div className="flex items-center justify-between text-xs font-medium text-muted">
              <span>{t.diskSpace}</span>
              <span className="flex h-8 w-8 items-center justify-center rounded-[10px] bg-canvas text-muted">
                <HardDrive className="h-4 w-4" />
              </span>
            </div>
            <div
              className={`mt-3 text-[28px] font-medium tracking-[-0.03em] tabular-nums ${
                isDiskLow(disk) ? 'text-warning' : 'text-ink'
              }`}
            >
              {disk ? formatBytes(disk.availableBytes) : '--'}
            </div>
            <div className="mt-1 text-[11px] text-subtle">
              {disk?.totalBytes && disk.availableBytes != null
                ? t.diskSpaceHint(
                    formatBytes(disk.totalBytes),
                    Math.round((1 - disk.availableBytes / disk.totalBytes) * 100),
                  )
                : ''}
            </div>
          </div>

          <div className="panel p-5">
            <div className="flex items-center justify-between text-xs font-medium text-muted">
              <span>{t.totalDisk}</span>
              <span className="flex h-8 w-8 items-center justify-center rounded-[10px] bg-canvas text-muted">
                <HardDrive className="h-4 w-4" />
              </span>
            </div>
            <div className="mt-3 text-[28px] font-medium tracking-[-0.03em] text-ink tabular-nums">
              {isStreaming || summary
                ? `${formatBytes(displayTotalDiskBytes)}${isStreaming ? '+' : ''}`
                : '--'}
            </div>
            <div className="mt-1 text-[11px] text-subtle">
              {t.ecosystemCount(diskBreakdownAgents.length)}
            </div>
          </div>

          <div className="panel border-accent/20 p-5">
            <div className="flex items-center justify-between text-xs font-medium text-muted">
              <span>{t.recClean}</span>
              <span className="flex h-8 w-8 items-center justify-center rounded-[10px] bg-accent-soft text-accent">
                <Sparkles className="h-4 w-4" />
              </span>
            </div>
            <div className="mt-3 text-[28px] font-medium tracking-[-0.03em] text-accent-strong tabular-nums">
              {isStreaming || summary
                ? `${formatBytes(displayRecommendedBytes)}${isStreaming ? '+' : ''}`
                : '--'}
            </div>
            <div className="mt-1 text-[11px] text-subtle">{t.recItemsCount(recCount)}</div>
          </div>

          <div className="panel p-5">
            <div className="flex items-center justify-between text-xs font-medium text-muted">
              <span>{t.orphanMcp}</span>
              <span className="flex h-8 w-8 items-center justify-center rounded-[10px] bg-canvas text-muted">
                <Cpu className="h-4 w-4" />
              </span>
            </div>
            <div
              className={`mt-3 text-[28px] font-medium tracking-[-0.03em] tabular-nums ${
                (summary?.orphanMcpCount ?? 0) > 0 ? 'text-warning' : 'text-success'
              }`}
            >
              {summary ? summary.orphanMcpCount : '--'}
            </div>
            <div className="mt-1 text-[11px] text-subtle">{t.orphanMcpHint}</div>
          </div>

          <div className="panel p-5">
            <div className="flex items-center justify-between text-xs font-medium text-muted">
              <span>{t.issuesAndTrash}</span>
              <span className="flex h-8 w-8 items-center justify-center rounded-[10px] bg-canvas text-muted">
                <HeartPulse className="h-4 w-4" />
              </span>
            </div>
            <div className="mt-3 text-[28px] font-medium tracking-[-0.03em] text-ink tabular-nums">
              {summary ? `${summary.doctorIssueCount} / ${trashBatches.length}` : '--'}
            </div>
            <div className="mt-1 text-[11px] text-subtle">{t.trashHint}</div>
          </div>
        </div>

        <nav className="mx-auto flex w-full max-w-[1440px] flex-wrap items-center gap-1 px-6 pt-4">
          {[
            { id: 'cleanup' as const, label: t.tabCleanup(rawItems.length), icon: Trash2 },
            {
              id: 'mcp' as const,
              label: t.tabMcp(mcpAttentionCount),
              icon: Activity,
            },
            {
              id: 'doctor' as const,
              label: t.tabDoctor(summary?.doctorIssueCount ?? 0),
              icon: Wrench,
            },
            {
              id: 'trash' as const,
              label: t.tabTrash(trashBatches.length),
              icon: ArchiveRestore,
            },
            {
              id: 'settings' as const,
              label: t.tabSettings,
              icon: SlidersHorizontal,
            },
          ].map(({ id, label, icon: Icon }) => (
            <button
              key={id}
              type="button"
              aria-pressed={tab === id}
              onClick={() => setTab(id)}
              className={`flex items-center gap-2 rounded-[10px] px-4 py-2 text-[13px] font-medium transition-all duration-150 ${
                tab === id
                  ? 'bg-surface text-ink shadow-sm ring-1 ring-line'
                  : 'text-muted hover:bg-line-soft/70 hover:text-ink'
              }`}
            >
              <Icon className={`h-3.5 w-3.5 ${tab === id ? 'text-accent' : ''}`} />
              <span>{label}</span>
            </button>
          ))}
        </nav>

        {banner && (
          <div
            role="alert"
            aria-live="polite"
            className={`mx-auto mt-3 flex w-[calc(100%_-_3rem)] max-w-[1392px] items-center justify-between rounded-xl border px-4 py-2.5 text-xs ${
              banner.kind === 'error'
                ? 'border-danger/25 bg-danger-soft text-danger'
                : banner.kind === 'success'
                  ? 'border-success/25 bg-success-soft text-success'
                  : 'border-accent/25 bg-accent-soft text-accent-strong'
            }`}
          >
            <span>{banner.text}</span>
            <button
              type="button"
              onClick={() => setBanner(null)}
              aria-label="Close"
              className="icon-btn -mr-1 h-7 w-7"
            >
              <X className="h-3.5 w-3.5" />
            </button>
          </div>
        )}

        <main className="mx-auto min-h-0 w-full max-w-[1440px] flex-1 overflow-y-auto px-6 py-5">
          {tab === 'cleanup' && (
            <CleanupTab
              t={t}
              loading={loading}
              isStreaming={isStreaming}
              showSkeleton={showSkeleton}
              streamCompleted={streamState.completed}
              streamTotal={streamState.total}
              activeAgents={streamState.activeAgents}
              highlightedItemIds={highlightedItemIds}
              settlingFading={settlingFading}
              busy={busy}
              config={config}
              totalDiskUsageBytes={displayTotalDiskBytes}
              diskBreakdownAgents={diskBreakdownAgents}
              rawItems={rawItems}
              allItems={allItems}
              selectedAgent={selectedAgent}
              setSelectedAgent={setSelectedAgent}
              recFilter={recFilter}
              setRecFilter={setRecFilter}
              searchQuery={searchQuery}
              setSearchQuery={setSearchQuery}
              selectedIds={selectedIds}
              setSelectedIds={setSelectedIds}
              selectedBytes={selectedBytes}
              recCount={recCount}
              optCount={optCount}
              exemptCount={exemptCount}
              toggleItem={toggleItem}
              onMoveToTrash={() => void handleClean(false)}
              onRequestPermanentDelete={() => setConfirmPermanent(true)}
              onIgnorePath={(p) => void handleIgnorePath(p)}
              onIgnoreAgent={(a) => void handleIgnoreAgent(a)}
              onRevealPath={(p) => void handleRevealPath(p)}
            />
          )}

          {tab === 'mcp' && overview && (
            <McpTab
              t={t}
              busy={busy}
              coldThresholdDays={config?.cold_threshold_days ?? 14}
              mcp={overview.mcp}
              onKillOrphan={(pid) => void handleKillOrphan(pid)}
              onKillAllOrphans={() => void handleKillAllOrphans()}
            />
          )}

          {tab === 'doctor' && overview && (
            <DoctorTab
              t={t}
              lang={lang}
              busy={busy}
              doctors={overview.doctors}
              backups={backups}
              onFixAll={() => void handleDoctorFix(null)}
              onFixSingle={(id) => void handleDoctorFix([id])}
              onRestoreBackup={(id) => void handleRestoreBackup(id)}
              onDeleteBackup={(id) => void handleDeleteBackup(id)}
              onPruneBackups={() => void handlePruneBackups()}
            />
          )}

          {tab === 'trash' && (
            <TrashTab
              t={t}
              lang={lang}
              busy={busy}
              config={config}
              trashBatches={trashBatches}
              onPruneTrash={() => void handlePruneTrash()}
              onPurgeAll={() => void handlePurgeAll()}
              onRestoreBatch={(id) => void handleRestoreBatch(id)}
              onPurgeBatch={(id) => void handlePurgeBatch(id)}
            />
          )}

          {tab === 'settings' && (
            <SettingsTab
              t={t}
              busy={busy}
              config={config}
              onSaveConfig={(next) => void handleSaveConfig(next)}
              onIgnorePath={(p) => void handleIgnorePath(p)}
              onUnignorePath={(p) => void handleUnignorePath(p)}
              onIgnoreAgent={(a) => void handleIgnoreAgent(a)}
              onUnignoreAgent={(a) => void handleUnignoreAgent(a)}
            />
          )}
        </main>
      </div>

      {confirmPermanent && (
        <div
          role="dialog"
          aria-modal="true"
          aria-labelledby="confirm-permanent-title"
          onClick={() => setConfirmPermanent(false)}
          className="fixed inset-0 z-50 flex items-center justify-center bg-ink/35 px-4 backdrop-blur-xs"
        >
          <div
            onClick={(e) => e.stopPropagation()}
            className="w-full max-w-md rounded-2xl border border-danger/25 bg-surface p-6 shadow-raised"
          >
            <div className="flex items-start gap-3">
              <div className="flex h-10 w-10 shrink-0 items-center justify-center rounded-xl bg-danger-soft text-danger ring-1 ring-danger/15">
                <ShieldAlert className="h-5 w-5" />
              </div>
              <div className="min-w-0 flex-1">
                <h2
                  id="confirm-permanent-title"
                  className="font-display text-2xl font-medium tracking-[-0.02em]"
                >
                  {t.confirmPermanentTitle}
                </h2>
                <p className="mt-2 text-xs leading-relaxed text-muted">
                  {t.confirmPermanentDesc(selectedIds.size, formatBytes(selectedBytes))}
                </p>
              </div>
            </div>
            <div className="mt-6 flex justify-end gap-2.5">
              <button
                type="button"
                autoFocus
                onClick={() => setConfirmPermanent(false)}
                className="btn btn-secondary"
              >
                {t.cancel}
              </button>
              <button
                type="button"
                onClick={() => {
                  setConfirmPermanent(false);
                  void handleClean(true);
                }}
                className="btn btn-danger"
              >
                {t.confirmDelete}
              </button>
            </div>
          </div>
        </div>
      )}
    </div>
  );
}
