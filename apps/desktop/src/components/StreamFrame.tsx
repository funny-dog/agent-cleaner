export type StreamFramePosition = 'none' | 'single' | 'top' | 'middle' | 'bottom';

/**
 * Resolve contiguous inline selection frame position (`none | single | top | middle | bottom`)
 * for each row in a list. Adjacent highlighted rows automatically fuse into one seamless frame
 * with O(N) single-pass cost and O(1) per-row rendering.
 */
export function resolveStreamFramePosition(
  index: number,
  ids: readonly string[],
  highlighted: ReadonlySet<string>,
): StreamFramePosition {
  if (highlighted.size === 0 || index < 0 || index >= ids.length) {
    return 'none';
  }
  if (!highlighted.has(ids[index])) {
    return 'none';
  }
  const prev = index > 0 && highlighted.has(ids[index - 1]);
  const next = index + 1 < ids.length && highlighted.has(ids[index + 1]);
  if (!prev && !next) return 'single';
  if (!prev && next) return 'top';
  if (prev && next) return 'middle';
  return 'bottom';
}

/**
 * Static diagonal cursor pointer + accent status pill (zero continuous frame-rate timers).
 * Non-interactive (`pointer-events-none`) so users can scroll or click freely underneath.
 */
export function CursorStatusPill({ text }: { text: string }) {
  return (
    <div
      aria-hidden="true"
      className="pointer-events-none relative inline-flex items-start select-none"
    >
      <svg
        width="13"
        height="15"
        viewBox="0 0 13 15"
        fill="none"
        className="relative z-10 -mr-1 shrink-0 drop-shadow-[0_2px_4px_hsl(var(--accent)/0.32)]"
      >
        <path
          d="M1.2 1.1L11.6 7.1L6.6 8.6L4.5 13.7L1.2 1.1Z"
          fill="hsl(var(--accent-strong))"
          stroke="hsl(var(--on-accent))"
          strokeWidth="1.2"
          strokeLinejoin="round"
        />
      </svg>
      <div className="mt-2.5 inline-flex items-center gap-1.5 rounded-full bg-accent-strong px-3 py-1.5 text-xs font-medium text-on-accent shadow-[0_6px_18px_hsl(var(--accent)/0.28)]">
        <span className="h-1.5 w-1.5 rounded-full bg-on-accent/90" />
        <span className="whitespace-nowrap">{text}</span>
      </div>
    </div>
  );
}

const SKELETON_ROWS = [
  { agentW: 'w-24', titleW: 'w-64', subW: 'w-48', pathW: 'w-80', sizeW: 'w-16' },
  { agentW: 'w-20', titleW: 'w-56', subW: 'w-44', pathW: 'w-72', sizeW: 'w-14' },
  { agentW: 'w-28', titleW: 'w-72', subW: 'w-52', pathW: 'w-64', sizeW: 'w-16' },
  { agentW: 'w-20', titleW: 'w-52', subW: 'w-40', pathW: 'w-76', sizeW: 'w-12' },
  { agentW: 'w-24', titleW: 'w-60', subW: 'w-48', pathW: 'w-68', sizeW: 'w-14' },
  { agentW: 'w-16', titleW: 'w-48', subW: 'w-36', pathW: 'w-60', sizeW: 'w-12' },
];

/**
 * Stage 1 static skeleton rows aligned to the real Cleanup table columns,
 * paired with a centered-right floating cursor status pill. Zero shimmer timers.
 */
export function CleanupTableSkeleton({ statusText }: { statusText: string }) {
  return (
    <div className="relative" role="status" aria-live="polite" aria-label={statusText}>
      <table className="w-full min-w-[820px] border-separate border-spacing-0 text-left text-xs">
        <tbody>
          {SKELETON_ROWS.map((row, idx) => (
            <tr key={idx} className="pointer-events-none">
              <td className="w-12 border-b border-line-soft px-4 py-4">
                <div className="h-4 w-4 rounded bg-line/80" />
              </td>
              <td className="w-36 border-b border-line-soft px-3 py-4">
                <div className={`h-3.5 ${row.agentW} rounded-full bg-line/80`} />
              </td>
              <td className="border-b border-line-soft px-3 py-4">
                <div className={`h-3.5 ${row.titleW} max-w-full rounded-full bg-line/85`} />
                <div className={`mt-2 h-2.5 ${row.subW} max-w-full rounded-full bg-line-soft`} />
                <div className={`mt-1.5 h-2.5 ${row.pathW} max-w-full rounded-full bg-line-soft/80`} />
              </td>
              <td className="w-28 border-b border-line-soft px-3 py-4">
                <div className="h-5 w-16 rounded-full bg-line/70" />
              </td>
              <td className="w-28 border-b border-line-soft px-3 py-4 text-right">
                <div className={`ml-auto h-3.5 ${row.sizeW} rounded-full bg-line/80`} />
              </td>
              <td className="w-40 border-b border-line-soft px-4 py-4 text-right">
                <div className="ml-auto h-6 w-20 rounded-lg bg-line-soft" />
              </td>
            </tr>
          ))}
        </tbody>
      </table>

      <div className="pointer-events-none absolute inset-0 flex items-center justify-center pl-16">
        <CursorStatusPill text={statusText} />
      </div>
    </div>
  );
}
