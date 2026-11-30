/**
 * 拖放文件的纯函数（无 DOM/副作用，便于单测）。
 *
 * 桌面（Tauri）拖放拿到的是**原生绝对路径**（`onDragDropEvent` 的 `paths`），
 * 不是浏览器 `DataTransfer.files`——后者出于安全不提供完整路径。因此这里
 * 只做「把路径合进表单文本域」与「落点归属」两件事，不做任何业务判定。
 */

/** 把新路径追加进表单字段（换行分隔）；去重、去空行、保留原顺序。 */
export function appendPaths(existing: string | undefined, paths: string[]): string {
  const lines = (existing ?? "")
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter(Boolean);
  const seen = new Set(lines);
  for (const path of paths) {
    const trimmed = path.trim();
    if (!trimmed || seen.has(trimmed)) continue;
    lines.push(trimmed);
    seen.add(trimmed);
  }
  return lines.join("\n");
}

interface ZoneRect {
  left: number;
  top: number;
  right: number;
  bottom: number;
}

/**
 * 按物理像素落点找到所属拖放区。
 *
 * Tauri 的 `DragDropEvent.position` 是**物理像素**，DOM 的 `getBoundingClientRect()`
 * 是 CSS 像素，所以要先除 `devicePixelRatio`。命中多个区时取面积最小的一个
 * （内层字段优先于外层容器）。
 */
export function dropZoneAt(
  zones: { field: string; rect: ZoneRect }[],
  position: { x: number; y: number },
  dpr = 1
): string | null {
  const x = position.x / dpr;
  const y = position.y / dpr;
  let best: { field: string; area: number } | null = null;
  for (const zone of zones) {
    const { left, top, right, bottom } = zone.rect;
    if (x < left || x > right || y < top || y > bottom) continue;
    const area = (right - left) * (bottom - top);
    if (best === null || area < best.area) best = { field: zone.field, area };
  }
  return best?.field ?? null;
}
