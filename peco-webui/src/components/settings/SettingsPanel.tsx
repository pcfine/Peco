// 设置页的统一面板壳：标题行（标题 + 说明 + 右对齐动作）+ 正文。
// 三个区共用同一壳，但正文各自不同 —— 壳只负责节奏，不负责内容。

import type { ReactNode } from "react";
import { InfoTip } from "@/components/common/InfoTip";
import { cn } from "@/lib/utils";

interface SettingsPanelProps {
  title: string;
  /** 标题旁的说明，收进 tooltip。 */
  hint?: string;
  /** 标题行右对齐的动作区。 */
  action?: ReactNode;
  /** 正文自带分隔线时（如列表）用 flush，去掉内边距。 */
  flush?: boolean;
  children: ReactNode;
}

export function SettingsPanel({
  title,
  hint,
  action,
  flush = false,
  children,
}: SettingsPanelProps) {
  return (
    <section className="rounded-lg border border-line bg-panel">
      <header className="flex flex-wrap items-center gap-2 border-b border-line px-4 py-2">
        <h2 className="text-sm font-semibold text-ink">{title}</h2>
        {hint && <InfoTip text={hint} />}
        {action && (
          <div className="ml-auto flex items-center gap-2">{action}</div>
        )}
      </header>
      <div className={cn(flush ? "" : "px-4 py-3")}>{children}</div>
    </section>
  );
}
