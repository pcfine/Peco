import type { ReactNode } from "react";
import { Loader2, XCircle } from "lucide-react";
import { Button } from "@/components/ui/button";
import type {
  OpenSpaceOnEnterState,
  SpaceOpenNoticePhase,
} from "@/components/spaces/useSpaceLifecycle";
import { errorText } from "@/lib/api";

/** 双开时对话列可窄到 412，chip 这一档只有 128 宽（12px 下 10 个汉字，不得更宽）。 */
const CHIP_WIDTH = "max-w-32 @lg/chat:max-w-52";

export type SpaceOpenNoticeProps =
  | { phase: Extract<SpaceOpenNoticePhase, "opening"> }
  | {
      phase: Extract<SpaceOpenNoticePhase, "failed">;
      error: unknown;
      onRetry: () => void;
    };

export function SpaceOpenNotice(props: SpaceOpenNoticeProps) {
  if (props.phase === "opening") {
    return (
      <p
        role="status"
        data-slot="space-open-notice"
        className="flex shrink-0 items-center gap-1.5 text-caption font-medium text-ink-muted"
      >
        <Loader2
          aria-hidden="true"
          className="size-3 shrink-0 motion-safe:animate-spin"
        />
        <span className="truncate">正在打开空间…</span>
      </p>
    );
  }

  // 失败原因是服务端原话、长度不定：最窄档只截断，`title` 与「重试」是可读面。
  const message = errorText(props.error);
  return (
    <div
      data-slot="space-open-notice"
      className={`${CHIP_WIDTH} flex shrink-0 items-center gap-1.5`}
    >
      <XCircle
        aria-hidden="true"
        className="size-3 shrink-0 text-destructive"
      />
      <span
        title={message}
        className="min-w-0 truncate text-caption font-medium text-destructive"
      >
        {message}
      </span>
      <Button size="sm" onClick={props.onRetry}>
        重试
      </Button>
    </div>
  );
}

/**
 * 只有 opening/failed 摆行内 chip：`not_open` 是常驻状态，状态符号已经说了话，
 * 出路说明由调用方挂到符号的悬停说明上（`statusHint`），不再占一行文字。
 */
export function openNoticeOf(
  state: Pick<OpenSpaceOnEnterState, "phase" | "error" | "retry">,
): ReactNode {
  switch (state.phase) {
    case "open":
    case "not_open":
      return null;
    case "opening":
      return <SpaceOpenNotice phase="opening" />;
    case "failed":
      return (
        <SpaceOpenNotice
          phase="failed"
          error={state.error}
          onRetry={state.retry}
        />
      );
  }
}
