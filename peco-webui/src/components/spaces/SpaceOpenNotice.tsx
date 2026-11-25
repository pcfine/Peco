// 自动打开唯一的界面，三态互斥：在开（进度）、开失败（错误 + 重试）、没实例（一句说明）。
// 没有「打开」按钮 —— 重开是「进入」这个动作的事，用户能做的只有重试一次失败的请求。

import { Loader2 } from "lucide-react";
import { ErrorBanner } from "@/components/common/ErrorBanner";
import { Button } from "@/components/ui/button";
import type { SpaceOpenNoticePhase } from "@/components/spaces/useSpaceLifecycle";
import { errorText } from "@/lib/api";

/**
 * 三态各自带齐要用的东西，互斥由类型保证：`not_open` 没有 `onRetry`，
 * 因此那一支画不出按钮（它要说的是「没有在途也没有失败」，没有可重试的动作）。
 */
export type SpaceOpenNoticeProps =
  | { phase: Extract<SpaceOpenNoticePhase, "opening"> }
  | {
      phase: Extract<SpaceOpenNoticePhase, "failed">;
      error: unknown;
      onRetry: () => void;
    }
  | { phase: Extract<SpaceOpenNoticePhase, "not_open">; text: string };

export function SpaceOpenNotice(props: SpaceOpenNoticeProps) {
  if (props.phase === "opening") {
    // 打开中不占错误色：这是正常过程，不是故障。
    return (
      <p
        role="status"
        data-slot="space-open-notice"
        className="flex shrink-0 items-center gap-1.5 py-3 text-caption font-medium text-ink-muted"
      >
        <Loader2
          aria-hidden="true"
          className="size-3 shrink-0 motion-safe:animate-spin"
        />
        <span className="min-w-0">正在打开空间…</span>
      </p>
    );
  }

  if (props.phase === "not_open") {
    // 一句话说清现状与出路：两个页面出路不同，文案由调用方给。
    return (
      <p
        data-slot="space-open-notice"
        className="shrink-0 py-3 text-caption font-medium text-ink-muted"
      >
        {props.text}
      </p>
    );
  }

  return (
    <div className="flex shrink-0 items-start gap-2 py-3">
      <div className="min-w-0 flex-1">
        <ErrorBanner message={errorText(props.error)} />
      </div>
      <Button size="sm" className="h-7" onClick={props.onRetry}>
        重试
      </Button>
    </div>
  );
}
