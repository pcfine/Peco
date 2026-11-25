import type { ReactNode } from "react";
import { describe, expect, it } from "vitest";
import { render, screen } from "@testing-library/react";
import { MemoryRouter } from "react-router-dom";
import { TooltipProvider } from "@/components/ui/tooltip";
import { SpaceChatHeader } from "@/components/spaces/SpaceChatHeader";
import { SpaceOpenNotice } from "@/components/spaces/SpaceOpenNotice";

const space = {
  name: "空间 D",
  label: null,
  work_dir: "/work/space-d",
  team_id: "ws_a",
  status: "open" as const,
  closed_at: null,
};

function renderHeader(titleNotice?: ReactNode) {
  return render(
    <MemoryRouter>
      <TooltipProvider>
        <SpaceChatHeader
          space={space}
          titleNotice={titleNotice}
          panelCollapsed={false}
          onExpandPanel={() => {}}
          onCollapseChat={() => {}}
          onClearConversation={() => {}}
          clearDisabled={false}
        />
      </TooltipProvider>
    </MemoryRouter>,
  );
}

describe("对话列的打开状态提示", () => {
  it("the notice shares the right-hand group so siblings keep their boxes", () => {
    renderHeader(<SpaceOpenNotice phase="opening" />);

    const notice = document.querySelector(
      '[data-slot="space-open-notice"]',
    ) as HTMLElement;
    const iconsGroup = screen.getByRole("button", { name: "清除对话" })
      .parentElement as HTMLElement;
    const rightGroup = iconsGroup.parentElement as HTMLElement;
    const teamLink = screen.getByRole("link", { name: "·ws_a" });

    expect(rightGroup.className).toContain("ml-auto");
    expect(notice.parentElement).toBe(rightGroup);
    expect(iconsGroup.parentElement).toBe(rightGroup);
    expect(rightGroup.lastElementChild).toBe(iconsGroup);
    expect(teamLink.parentElement).not.toBe(rightGroup);
    expect(teamLink.parentElement).not.toBe(notice.parentElement);
  });
});
