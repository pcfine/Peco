import { beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { AuthSection } from "@/components/settings/AuthSection";
import { changePassword, logout } from "@/api/auth";
import { getBrand } from "@/api/brand";
import { ApiError } from "@/lib/api";
import { useAuthStore } from "@/stores/authStore";

// 账号区只有两件事：改密码与登出。登出必须真发请求 —— 前端读不到那个
// HttpOnly cookie，本地删什么都等于没登出。自定义图标嵌在同一面板里，
// 它的取数 mock 掉，用例只关心账号这条链路。

vi.mock("@/api/auth", () => ({
  getAuthStatus: vi.fn(),
  login: vi.fn(),
  register: vi.fn(),
  logout: vi.fn(),
  changePassword: vi.fn(),
}));
vi.mock("@/api/brand", () => ({
  getBrand: vi.fn(async () => ({ image: "" })),
  setBrand: vi.fn(),
}));

function renderAuth() {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  return render(
    <QueryClientProvider client={client}>
      <AuthSection />
    </QueryClientProvider>,
  );
}

/** 改密码在弹窗里：先点「修改密码」打开，再填字段。 */
async function openDialog() {
  fireEvent.click(await screen.findByRole("button", { name: "修改密码" }));
  return screen.findByRole("dialog");
}

function fill(current: string, next: string, confirm = next) {
  fireEvent.change(screen.getByLabelText("当前密码"), {
    target: { value: current },
  });
  fireEvent.change(screen.getByLabelText("新密码"), {
    target: { value: next },
  });
  fireEvent.change(screen.getByLabelText("确认新密码"), {
    target: { value: confirm },
  });
}

function submit() {
  fireEvent.click(screen.getByRole("button", { name: "确认修改" }));
}

beforeEach(() => {
  vi.mocked(changePassword).mockReset();
  vi.mocked(logout).mockReset();
  useAuthStore.setState({
    registered: true,
    authenticated: true,
    username: "pcfine",
    checking: false,
  });
});

describe("设置页账号区", () => {
  it("两次新密码不一致：本地拦下，不发请求", async () => {
    renderAuth();
    await openDialog();

    fill("old-password", "new-password", "new-password2");
    submit();

    expect(screen.getByText("两次输入的密码不一致")).toBeInTheDocument();
    expect(changePassword).not.toHaveBeenCalled();
  });

  it("改密码成功：弹窗关闭，再打开时字段是空的", async () => {
    vi.mocked(changePassword).mockResolvedValue(undefined);
    renderAuth();
    await openDialog();

    fill("old-password", "new-password");
    submit();

    await waitFor(() =>
      expect(changePassword).toHaveBeenCalledWith({
        current_password: "old-password",
        new_password: "new-password",
      }),
    );
    await waitFor(() =>
      expect(screen.queryByRole("dialog")).not.toBeInTheDocument(),
    );

    await openDialog();
    expect(screen.getByLabelText("当前密码")).toHaveValue("");
    expect(screen.getByLabelText("新密码")).toHaveValue("");
  });

  it("当前密码不对：错误挂在该字段上，弹窗不关，会话态不动", async () => {
    vi.mocked(changePassword).mockRejectedValue(
      new ApiError("invalid credentials", {
        status: 401,
        code: "invalid_credentials",
      }),
    );
    renderAuth();
    await openDialog();

    fill("wrong-password", "new-password");
    submit();

    expect(await screen.findByText("当前密码不对")).toBeInTheDocument();
    expect(document.activeElement).toBe(screen.getByLabelText("当前密码"));
    expect(screen.getByRole("dialog")).toBeInTheDocument();
    expect(useAuthStore.getState().authenticated).toBe(true);
  });

  it("退出登录：发请求后才翻会话态", async () => {
    vi.mocked(logout).mockResolvedValue(undefined);
    renderAuth();

    fireEvent.click(screen.getByRole("button", { name: "退出登录" }));

    await waitFor(() => expect(logout).toHaveBeenCalledTimes(1));
    await waitFor(() =>
      expect(useAuthStore.getState().authenticated).toBe(false),
    );
    expect(useAuthStore.getState().username).toBeNull();
  });

  it("退出登录失败：保留会话态，把原因说出来", async () => {
    vi.mocked(logout).mockRejectedValue(new Error("连不上 daemon"));
    renderAuth();

    fireEvent.click(screen.getByRole("button", { name: "退出登录" }));

    expect(await screen.findByText("连不上 daemon")).toBeInTheDocument();
    expect(useAuthStore.getState().authenticated).toBe(true);
  });

  it("自定义图标与账号同面板，不单独占一行", async () => {
    renderAuth();

    expect(
      await screen.findByRole("heading", { name: "账号" }),
    ).toBeInTheDocument();
    expect(
      screen.getByRole("heading", { name: "自定义图标" }),
    ).toBeInTheDocument();
    // 图标控件嵌在账号面板里：上传按钮与账号动作同壳。
    expect(
      await screen.findByRole("button", { name: "上传图片" }),
    ).toBeInTheDocument();
    expect(getBrand).toHaveBeenCalled();
  });
});
