// 设置页的账号区：一行身份 + 两个动作，改密码在弹窗里完成。
//
// 退出登录只能靠服务端清 cookie —— 前端读不到 `peco_session`，本地删任何东西都不
// 等于登出，所以这里必须真发一次请求，成功后才翻会话态。

import { useEffect, useState, type FormEvent } from "react";
import { toast } from "sonner";
import { AuthField, AuthNotice } from "@/components/auth/AuthForm";
import { InfoTip } from "@/components/common/InfoTip";
import { BrandControls } from "@/components/settings/BrandControls";
import { SettingsPanel } from "@/components/settings/SettingsPanel";
import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { changePassword, logout } from "@/api/auth";
import { ApiError, errorText } from "@/lib/api";
import { confirmPasswordError, newPasswordError } from "@/lib/authForm";
import { useAuthStore } from "@/stores/authStore";

const CURRENT_FIELD = "password-current";
const NEW_FIELD = "password-new";
const CONFIRM_FIELD = "password-confirm";

export function AuthSection() {
  const username = useAuthStore((state) => state.username);
  const markUnauthenticated = useAuthStore(
    (state) => state.markUnauthenticated,
  );
  const [dialogOpen, setDialogOpen] = useState(false);
  const [current, setCurrent] = useState("");
  const [next, setNext] = useState("");
  const [confirm, setConfirm] = useState("");
  const [fieldErrors, setFieldErrors] = useState<Record<string, string>>({});
  const [notice, setNotice] = useState<{
    tone: "error" | "success";
    text: string;
  } | null>(null);
  const [busy, setBusy] = useState(false);
  const [signingOut, setSigningOut] = useState(false);

  // 焦点在提交之后送：提交中字段是禁用的，禁用元素抢不到焦点。
  useEffect(() => {
    const firstInvalid = Object.keys(fieldErrors)[0];
    if (firstInvalid) document.getElementById(firstInvalid)?.focus();
  }, [fieldErrors]);

  function openDialog() {
    setCurrent("");
    setNext("");
    setConfirm("");
    setFieldErrors({});
    setNotice(null);
    setDialogOpen(true);
  }

  async function onSignOut() {
    setSigningOut(true);
    setNotice(null);
    try {
      await logout();
      markUnauthenticated();
    } catch (error) {
      setNotice({ tone: "error", text: errorText(error) });
      setSigningOut(false);
    }
  }

  async function onChangePassword(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (busy) return;

    const nextErrors: Record<string, string> = {};
    if (current === "") nextErrors[CURRENT_FIELD] = "请填写当前密码";
    const passwordIssue = newPasswordError(next);
    if (passwordIssue) nextErrors[NEW_FIELD] = passwordIssue;
    const confirmIssue = confirmPasswordError(next, confirm);
    if (confirmIssue) nextErrors[CONFIRM_FIELD] = confirmIssue;

    setFieldErrors(nextErrors);
    if (Object.keys(nextErrors).length > 0) return;

    setBusy(true);
    setNotice(null);
    try {
      await changePassword({ current_password: current, new_password: next });
      setDialogOpen(false);
      toast.success("密码已更新");
    } catch (error) {
      if (error instanceof ApiError && error.code === "invalid_credentials") {
        setFieldErrors({ [CURRENT_FIELD]: "当前密码不对" });
      } else {
        setNotice({ tone: "error", text: errorText(error) });
      }
    } finally {
      setBusy(false);
    }
  }

  return (
    <SettingsPanel title="账号">
      <div className="flex flex-wrap items-center gap-2">
        <span className="min-w-0 truncate text-sm text-ink">
          {username ?? "local"}
        </span>
        <div className="ml-auto flex items-center gap-2">
          <Button
            type="button"
            variant="secondary"
            size="sm"
            onClick={openDialog}
          >
            修改密码
          </Button>
          <Button
            type="button"
            variant="ghost"
            size="sm"
            disabled={signingOut}
            aria-busy={signingOut}
            onClick={() => void onSignOut()}
          >
            退出登录
          </Button>
        </div>
      </div>

      {notice && !dialogOpen && (
        <AuthNotice message={notice.text} tone={notice.tone} className="mt-2" />
      )}

      {/* 自定义图标与账号同面板：它是本机身份的一部分，不单独占一行。 */}
      <div className="mt-3 border-t border-line pt-3">
        <div className="mb-2 flex items-center gap-2">
          <h3 className="text-sm font-medium text-ink">自定义图标</h3>
          <InfoTip text="对所有空间与团队生效" />
        </div>
        <BrandControls />
      </div>

      <Dialog
        open={dialogOpen}
        onOpenChange={(open) => {
          if (!open && !busy) setDialogOpen(false);
        }}
      >
        <DialogContent className="sm:max-w-sm">
          <DialogHeader>
            <DialogTitle>修改密码</DialogTitle>
            <DialogDescription>验证当前密码后设置新密码。</DialogDescription>
          </DialogHeader>

          <form onSubmit={onChangePassword} className="space-y-3" noValidate>
            <AuthField
              id={CURRENT_FIELD}
              name="current_password"
              label="当前密码"
              type="password"
              value={current}
              onChange={(event) => setCurrent(event.target.value)}
              autoComplete="current-password"
              error={fieldErrors[CURRENT_FIELD]}
              disabled={busy}
            />
            <AuthField
              id={NEW_FIELD}
              name="new_password"
              label="新密码"
              type="password"
              value={next}
              onChange={(event) => setNext(event.target.value)}
              autoComplete="new-password"
              error={fieldErrors[NEW_FIELD]}
              disabled={busy}
            />
            <AuthField
              id={CONFIRM_FIELD}
              name="confirm_password"
              label="确认新密码"
              type="password"
              value={confirm}
              onChange={(event) => setConfirm(event.target.value)}
              autoComplete="new-password"
              error={fieldErrors[CONFIRM_FIELD]}
              disabled={busy}
            />
            {notice && dialogOpen && (
              <AuthNotice message={notice.text} tone={notice.tone} />
            )}
            <DialogFooter>
              <Button
                type="button"
                variant="ghost"
                size="sm"
                disabled={busy}
                onClick={() => setDialogOpen(false)}
              >
                取消
              </Button>
              <Button type="submit" size="sm" disabled={busy} aria-busy={busy}>
                {busy ? "修改中…" : "确认修改"}
              </Button>
            </DialogFooter>
          </form>
        </DialogContent>
      </Dialog>
    </SettingsPanel>
  );
}
