import { describe, expect, it } from "vitest";
import { appendPaths, dropZoneAt } from "./fileDrop";

describe("拖放路径的纯函数", () => {
  it("追加路径：去重、去空行、保留原顺序", () => {
    expect(appendPaths("a.txt\n\nb.txt", ["b.txt", "  ", "c.txt", "a.txt"])).toBe(
      "a.txt\nb.txt\nc.txt"
    );
  });

  it("追加路径：空输入不产生多余换行", () => {
    expect(appendPaths(undefined, ["x.txt"])).toBe("x.txt");
    expect(appendPaths("x.txt", [])).toBe("x.txt");
  });

  it("命中落点：物理坐标按 dpr 换算，面积最小的命中区胜出", () => {
    const zones = [
      {
        field: "outer",
        rect: { left: 0, top: 0, right: 400, bottom: 300 }
      },
      {
        field: "inner",
        rect: { left: 20, top: 20, right: 120, bottom: 80 }
      }
    ];
    // 物理像素 100x100，dpr=2 → CSS 50x50，落在 inner 内。
    expect(dropZoneAt(zones, { x: 100, y: 100 }, 2)).toBe("inner");
    expect(dropZoneAt(zones, { x: 700, y: 700 }, 2)).toBeNull();
  });
});
