import type { ReactNode } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { renderHook, waitFor } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { useOpenSpaceOnEnter } from "@/components/spaces/useSpaceLifecycle";
import { openSpace } from "@/api/spaces";
import type { Space } from "@/types/daemon";

// 自动打开的放行规则：进入一枪、open 站住一阵后翻回 closed 再一枪、失败不自动重试。
// 数据由用例直接喂给 hook —— 轮询在新对象里改内容，与真实世界一致。
// 时钟拿在手里：翻转重开要求 open 站住 ≥15s，用例得把时间拨过去。

vi.mock("@/api/spaces", () => ({
  openSpace: vi.fn(),
  closeSpace: vi.fn(),
}));

const openMock = vi.mocked(openSpace);

let now = 1_760_000_000_000;

function spaceView(wsId: string, overrides: Partial<Space> = {}): Space {
  return {
    ws_id: wsId,
    work_dir: `/tmp/spaces/${wsId}/work`,
    team_id: "research",
    label: null,
    name: null,
    exit_policy: "inherit",
    effective_exit_policy: "keep",
    status: "closed",
    closed_at: null,
    last_opened_at: null,
    reserved: false,
    inflight_dispatch: 0,
    inflight_foreign: 0,
    marker: null,
    ...overrides,
  };
}

const openedView = (wsId: string) =>
  spaceView(wsId, {
    status: "open",
    last_opened_at: "2026-11-26 12:00:00",
  });

function makeWrapper() {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  });
  return ({ children }: { children: ReactNode }) => (
    <QueryClientProvider client={client}>{children}</QueryClientProvider>
  );
}

function renderOpen(initial: { wsId?: string; space?: Space } = {}) {
  return renderHook(
    ({ wsId, space }: { wsId: string; space?: Space }) =>
      useOpenSpaceOnEnter(wsId, space),
    {
      wrapper: makeWrapper(),
      initialProps: { wsId: initial.wsId ?? "ws_a", space: initial.space },
    },
  );
}

beforeEach(() => {
  now = 1_760_000_000_000;
  vi.spyOn(Date, "now").mockImplementation(() => now);
  openMock.mockReset();
  openMock.mockImplementation(async (wsId: string) => openedView(wsId));
});

afterEach(() => {
  vi.restoreAllMocks();
});

describe("useOpenSpaceOnEnter 的放行闸", () => {
  it("清单到手才发进入一枪；状态不变的轮询不重发", async () => {
    const closed = spaceView("ws_a");
    const { result, rerender } = renderOpen();

    // 数据未到手：不发请求，相位按 open 算（加载窗口不画未打开）。
    expect(openMock).not.toHaveBeenCalled();
    expect(result.current.phase).toBe("open");

    rerender({ wsId: "ws_a", space: closed });
    await waitFor(() => expect(openMock).toHaveBeenCalledTimes(1));
    expect(openMock).toHaveBeenCalledWith("ws_a");

    // 轮询：新对象、内容不变或只动无关字段，都不得再发。
    now += 60_000;
    rerender({ wsId: "ws_a", space: { ...closed } });
    rerender({
      wsId: "ws_a",
      space: { ...closed, closed_at: "2026-11-26 11:00:00" },
    });
    expect(openMock).toHaveBeenCalledTimes(1);
  });

  it("open 站住一阵后翻回 closed：自动再开一枪，再翻转还能再开", async () => {
    const { rerender } = renderOpen({ space: spaceView("ws_a") });
    await waitFor(() => expect(openMock).toHaveBeenCalledTimes(1));

    // 打开成功，轮询带回 open。
    rerender({ wsId: "ws_a", space: openedView("ws_a") });
    // 实例被外部关掉（daemon 重启、空闲回收）：下一轮轮询翻回 closed。
    now += 16_000;
    rerender({
      wsId: "ws_a",
      space: spaceView("ws_a", { closed_at: "2026-11-26 12:30:00" }),
    });
    await waitFor(() => expect(openMock).toHaveBeenCalledTimes(2));

    // 重开成功 → 站住一阵 → 再次被关：每一次够格的翻转都放行一次。
    rerender({ wsId: "ws_a", space: openedView("ws_a") });
    now += 16_000;
    rerender({ wsId: "ws_a", space: spaceView("ws_a") });
    await waitFor(() => expect(openMock).toHaveBeenCalledTimes(3));
  });

  it("open 刚落地就翻回 closed：实例立不住，不补枪（防热循环）", async () => {
    const { result, rerender } = renderOpen({ space: spaceView("ws_a") });
    await waitFor(() => expect(openMock).toHaveBeenCalledTimes(1));

    // 成功回执把数据写成 open，紧接着的重取又说 closed —— 间隔不到 15s。
    rerender({ wsId: "ws_a", space: openedView("ws_a") });
    rerender({ wsId: "ws_a", space: spaceView("ws_a") });
    expect(openMock).toHaveBeenCalledTimes(1);
    expect(result.current.phase).toBe("not_open");

    // 之后的轮询一直 closed：没有新的够格翻转，不再自动发。
    now += 60_000;
    rerender({
      wsId: "ws_a",
      space: spaceView("ws_a", { closed_at: "2026-11-26 12:31:00" }),
    });
    expect(openMock).toHaveBeenCalledTimes(1);
  });

  it("打开失败不自动重试；重试是显式动作", async () => {
    openMock.mockRejectedValueOnce(new Error("boom"));
    const closed = spaceView("ws_a");
    const { result, rerender } = renderOpen({ space: closed });

    await waitFor(() => expect(result.current.phase).toBe("failed"));
    now += 60_000;
    rerender({ wsId: "ws_a", space: { ...closed } });
    rerender({
      wsId: "ws_a",
      space: { ...closed, closed_at: "2026-11-26 11:00:00" },
    });
    expect(openMock).toHaveBeenCalledTimes(1);

    result.current.retry();
    await waitFor(() => expect(openMock).toHaveBeenCalledTimes(2));
  });

  it("翻转重开失败也停在 failed：不会每轮轮询循环重发", async () => {
    const { result, rerender } = renderOpen({ space: spaceView("ws_a") });
    await waitFor(() => expect(openMock).toHaveBeenCalledTimes(1));
    rerender({ wsId: "ws_a", space: openedView("ws_a") });

    now += 16_000;
    openMock.mockRejectedValueOnce(new Error("still down"));
    rerender({ wsId: "ws_a", space: spaceView("ws_a") });
    await waitFor(() => expect(result.current.phase).toBe("failed"));
    expect(openMock).toHaveBeenCalledTimes(2);

    // 后续轮询一直 closed：没有新的翻转，不再自动发。
    now += 60_000;
    rerender({
      wsId: "ws_a",
      space: spaceView("ws_a", { closed_at: "2026-11-26 12:31:00" }),
    });
    expect(openMock).toHaveBeenCalledTimes(2);
  });

  it("A→B 换空间：A 的 open 不算 B 的翻转，B 走自己的进入一枪", async () => {
    const { rerender } = renderOpen({ space: openedView("ws_a") });
    await waitFor(() => expect(openMock).toHaveBeenCalledTimes(1));

    now += 16_000;
    rerender({ wsId: "ws_b", space: spaceView("ws_b") });
    await waitFor(() => expect(openMock).toHaveBeenCalledTimes(2));
    expect(openMock).toHaveBeenLastCalledWith("ws_b");
  });

  it("trashed 的空间不发 POST /open", async () => {
    const { result } = renderOpen({
      space: spaceView("ws_a", { state: "trashed" }),
    });
    expect(openMock).not.toHaveBeenCalled();
    expect(result.current.phase).toBe("not_open");
  });
});
