// 行内说明收进 tooltip：静止态只留一枚信息图标，hover/聚焦才展开解释。
// `aria-label` 与 tooltip 同文 —— 读屏用户与鼠标用户听到的是同一句话。
// 自带 TooltipProvider：设置页各区在测试里单独渲染，不依赖 App 级 Provider。

import { Info } from "lucide-react";
import {
  Tooltip,
  TooltipContent,
  TooltipProvider,
  TooltipTrigger,
} from "@/components/ui/tooltip";

export function InfoTip({ text }: { text: string }) {
  return (
    <TooltipProvider>
      <Tooltip>
        <TooltipTrigger asChild>
          <button
            type="button"
            aria-label={text}
            className="grid size-5 shrink-0 place-items-center rounded-full text-ink-faint transition-colors duration-[120ms] hover:text-ink"
          >
            <Info aria-hidden="true" className="size-3.5" />
          </button>
        </TooltipTrigger>
        <TooltipContent className="max-w-72">{text}</TooltipContent>
      </Tooltip>
    </TooltipProvider>
  );
}
