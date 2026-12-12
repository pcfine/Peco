// 取流地址是 `<img>`/`<video>` 的 src 字面量，不经 axios：编码错一个字符
// 只会在浏览器里表现成「图裂了」，所以这里把编码规则钉死。

import { describe, expect, it } from "vitest";
import { spaceFileContentUrl } from "@/api/spaces";

describe("spaceFileContentUrl", () => {
  it("拼出 content 端点并对 path 整体编码", () => {
    expect(spaceFileContentUrl("ws_1", "a/b.png")).toBe(
      "/api/spaces/ws_1/files/content?path=a%2Fb.png",
    );
  });

  it("中文、空格、#、? 都不许进 query 语义", () => {
    const url = spaceFileContentUrl("ws 1", "图 片#1?.png");
    expect(url).toContain("/api/spaces/ws%201/files/content?");
    expect(url).toContain("path=%E5%9B%BE%20%E7%89%87%231%3F.png");
    expect(url).not.toContain("#");
  });

  it("rev 与 download 是追加参数，缺省都不出现", () => {
    expect(spaceFileContentUrl("ws_1", "a.png")).not.toContain("v=");
    expect(spaceFileContentUrl("ws_1", "a.png")).not.toContain("download");

    const withOpts = spaceFileContentUrl("ws_1", "a.png", {
      rev: "42-2026-12-12 08:00:00",
      download: true,
    });
    expect(withOpts).toContain("download=1");
    expect(withOpts).toContain(`v=${encodeURIComponent("42-2026-12-12 08:00:00")}`);
    // path 永远是第一个参数
    expect(withOpts.indexOf("path=")).toBeLessThan(withOpts.indexOf("download=1"));
  });
});
