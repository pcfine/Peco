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

export interface OpenSpaceOnEnterState {
  phase: SpaceOpenPhase;
  /** 失败原因；由横幅交给用户，这一层不弹 toast。 */
  error: unknown;
  retry: () => void;
}

/**
 * 进入空间即自动打开。effect 的依赖不含 `space`：打开只绑「进入」这个动作，
 * 15s 一轮的轮询数据不得触发重开。
 * `attempted` 按 `ws_id` 只放行一次，失败不自动重试 —— 重发是 `retry`。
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

  useEffect(() => {
    if (!decided || trashed) return;
    if (attempted.current === wsId) return;
    attempted.current = wsId;
    mutate(wsId);
  }, [wsId, decided, trashed, mutate]);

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

/**
 * 相位只看本轮请求与手上这份数据：在途是 `opening`，上一轮失败是 `failed`，
 * 数据到手但说没实例是 `not_open`，其余是 `open`（含数据未到手的骨架阶段 ——
 * 那时不说话）。
 */
function phaseOf(
  space: Space | undefined,
  run: { opening: boolean; failed: unknown },
): SpaceOpenPhase {
  if (run.opening) return "opening";
  // `open` 压过陈旧的失败：一次失败的重试不该把活着的空间报成失败。
  if (space?.status === "open") return "open";
  if (run.failed) return "failed";
  if (space === undefined) return "open";
  return "not_open";
}
