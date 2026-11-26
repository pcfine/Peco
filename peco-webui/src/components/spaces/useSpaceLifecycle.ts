// 空间的开关动作。关闭被 409 拦下时，两个在飞计数直接来自那一刻的响应体，
// 不从空间详情里另取一份 —— 详情里的是 15s 前的数，而挡住决定的就是这一刻的数。

import { useEffect, useRef } from "react";
import { useMutation, useQueryClient } from "@tanstack/react-query";
import { toast } from "sonner";
import { closeSpace, openSpace } from "@/api/spaces";
import { ApiError, errorText } from "@/lib/api";
import { useOpenSpacesStore } from "@/stores/openSpacesStore";
import type { Space } from "@/types/daemon";

export interface InflightCounts {
  dispatch: number;
  foreign: number;
}

/**
 * 409 `inflight_tasks` 的计数就在错误体里，比再查一遍详情准。
 * 其余错误返回 null，由调用方按普通失败展示。
 */
export function inflightGate(error: unknown): InflightCounts | null {
  if (!(error instanceof ApiError) || error.code !== "inflight_tasks") {
    return null;
  }
  return {
    dispatch: error.inflightDispatch ?? 0,
    foreign: error.inflightForeign ?? 0,
  };
}

export interface CloseSpaceState {
  close: () => void;
  closing: boolean;
}

/**
 * 关闭空间：只在空闲时发起，所以 409 说明计数在点击前后变了 —— 不提供强制关闭
 * （关闭会卸载实例，在飞的活没有落点），只提示并刷新计数，让按钮自己变灰。
 */
export function useCloseSpace(wsId: string): CloseSpaceState {
  const queryClient = useQueryClient();

  const mutation = useMutation({
    mutationFn: () => closeSpace(wsId),
    onSuccess: () => {
      // 关闭即离开打开集：左栏的「已打开」只留活实例。
      useOpenSpacesStore.getState().close(wsId);
      toast.success("空间已关闭");
      void queryClient.invalidateQueries({ queryKey: ["space", wsId] });
      void queryClient.invalidateQueries({ queryKey: ["spaces"] });
      void queryClient.invalidateQueries({ queryKey: ["space-tasks", wsId] });
    },
    onError: (error) => {
      const gate = inflightGate(error);
      if (gate) {
        toast.error(
          `还有 ${gate.dispatch + gate.foreign} 个任务在飞，等工作结束再关闭`,
        );
        void queryClient.invalidateQueries({ queryKey: ["spaces"] });
        return;
      }
      toast.error(errorText(error));
    },
  });

  return {
    close: () => mutation.mutate(),
    closing: mutation.isPending,
  };
}

/** `not_open` 只用来选提示文案，不是「实例活着」的判据：面板仍只看 `space.data.status`。 */
export type SpaceOpenPhase = "open" | "opening" | "failed" | "not_open";

export type SpaceOpenNoticePhase = Exclude<SpaceOpenPhase, "open">;

/**
 * 开成功后至少过这么久，翻回 closed 才算「被外部关掉」（回收、重启）。
 * 成功回执刚落、重取立刻说 closed 的是「实例立不住」：自动重开只会热循环，
 * 那种情况保留旧行为 —— 不补枪，出路交给状态符号与手动重试。
 */
const FLIP_REOPEN_MIN_OPEN_MS = 15_000;

export interface OpenSpaceOnEnterState {
  phase: SpaceOpenPhase;
  /** 失败原因；由横幅交给用户，这一层不弹 toast。 */
  error: unknown;
  retry: () => void;
}

/**
 * 进入空间即自动打开。打开只绑「进入」与 open→closed 翻转两件事，
 * 状态不变的轮询数据不得触发重开。
 * `attempted` 按 `ws_id` 只放行一次，失败不自动重试 —— 重发是 `retry`。
 * 例外：数据亲眼见过 `open` 站住一阵（`FLIP_REOPEN_MIN_OPEN_MS`）又翻回非 open
 * （实例被外部关掉，如 daemon 重启、空闲回收）时再放行一次 —— 否则页面会停在
 * 「没有会话可用」，只能离开再进来。回执刚落就翻回的不补枪：那是实例立不住。
 * `trashed` 不发 `POST /open`：回 409 `space_trashed`，这一枪注定失败。
 */
export function useOpenSpaceOnEnter(
  wsId: string,
  space: Space | undefined,
): OpenSpaceOnEnterState {
  const queryClient = useQueryClient();
  const attempted = useRef<string | null>(null);

  const mutation = useMutation({
    mutationFn: (id: string) => openSpace(id),
    onSuccess: (opened, id) => {
      // 自动动作不弹 toast：用户只是进了这个空间，没有「完成了一件事」。
      queryClient.setQueryData(["space", id], opened);
      void queryClient.invalidateQueries({ queryKey: ["space", id] });
      void queryClient.invalidateQueries({ queryKey: ["spaces"] });
      void queryClient.invalidateQueries({ queryKey: ["space-tasks", id] });
    },
  });
  const { mutate } = mutation;

  const decided = space !== undefined;
  const trashed = space?.state === "trashed";
  const isOpen = space?.status === "open";

  // 上一次数据里的打开状态与首次见到 open 的时刻，按 `ws_id` 记：
  // A→B 换空间时 A 的 open 不算 B 的翻转。
  const lastSeen = useRef<{ wsId: string; open: boolean; since: number } | null>(
    null,
  );

  useEffect(() => {
    if (!decided) return;
    const last = lastSeen.current;
    const now = Date.now();
    const sameWs = last !== null && last.wsId === wsId;
    // open→非 open 的翻转（实例被外部关掉：daemon 重启、空闲回收）重新放行一次，
    // 把空间自动开回来。两道限定：一直关着不算翻转（失败不自动重试的约定不变）；
    // open 没站住 FLIP_REOPEN_MIN_OPEN_MS 也不算 —— 成功回执刚落、重取立刻说
    // closed 的是实例立不住，补枪只会热循环。
    if (
      sameWs &&
      last.open &&
      !isOpen &&
      now - last.since >= FLIP_REOPEN_MIN_OPEN_MS
    ) {
      attempted.current = null;
    }
    lastSeen.current = {
      wsId,
      open: isOpen,
      since: sameWs && last.open && isOpen ? last.since : now,
    };
    if (trashed) return;
    if (attempted.current === wsId) return;
    attempted.current = wsId;
    mutate(wsId);
  }, [wsId, decided, isOpen, trashed, mutate]);

  const opening = mutation.isPending && mutation.variables === wsId;
  // 页面在 A→B 之间不重挂载：上一轮的状态不能算到下一个空间头上。
  const failed = mutation.variables === wsId ? mutation.error : null;

  return {
    phase: phaseOf(space, { opening, failed }),
    error: failed,
    retry: () => {
      // 显式动作，不经过 `attempted` 那道闸：用户点一次就发一次。
      if (wsId) mutate(wsId);
    },
  };
}

/** 判序即不变量：数据说 `open` 就是终态，压过在途与陈旧的失败；数据未到手也按它算。 */
function phaseOf(
  space: Space | undefined,
  run: { opening: boolean; failed: unknown },
): SpaceOpenPhase {
  if (space?.status === "open") return "open";
  if (run.opening) return "opening";
  if (run.failed) return "failed";
  if (space === undefined) return "open";
  return "not_open";
}
