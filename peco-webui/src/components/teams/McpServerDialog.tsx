// MCP server 表单弹窗：新建与编辑同构 —— stdio / sse / streamable_http 三种形态
// 差异大，表单比裸 JSON 更适合。编辑态预填当前配置（即「配置显示」），名称只读
// （名称是 mcpServers 的键，agent 按名引用，改名会让引用失效）。提交时只动这一项，
// 其余 server 与顶层其它键原样带回去（PUT 是整份替换）；编辑态还把该 server 的
// 额外字段（description 等后端 flatten 保留的键）合并回去，免得往返时丢。

import { useState } from "react";
import { useMutation, useQueryClient } from "@tanstack/react-query";
import { toast } from "sonner";
import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";
import { Switch } from "@/components/ui/switch";
import { Textarea } from "@/components/ui/textarea";
import { updateMcpConfig, type McpConfig } from "@/api/mcp";
import { errorText, type ResourceScope } from "@/lib/api";

type Transport = "stdio" | "sse" | "streamable_http";

const TRANSPORT_LABELS: Record<Transport, string> = {
  stdio: "stdio（本地进程）",
  sse: "sse（远程 SSE）",
  streamable_http: "streamable_http（远程 HTTP）",
};

/** 表单建模的键 —— 之外的都算额外字段，编辑时原样保留。 */
const KNOWN_KEYS = new Set([
  "transport",
  "enabled",
  "command",
  "args",
  "env",
  "url",
  "headers",
  "timeoutSecs",
  "maxRetries",
]);

/** 表单里 args / env / headers 都是多行文本，提交时再拆成结构。 */
interface FormState {
  name: string;
  transport: Transport;
  enabled: boolean;
  command: string;
  argsText: string;
  envText: string;
  url: string;
  headersText: string;
  timeoutSecs: number;
  maxRetries: number;
}

const EMPTY_FORM: FormState = {
  name: "",
  transport: "stdio",
  enabled: true,
  command: "",
  argsText: "",
  envText: "",
  url: "",
  headersText: "",
  timeoutSecs: 30,
  maxRetries: 3,
};

/** 去掉值两侧成对的引号（`KEY="v"` 与环境变量文件的写法保持一致）。 */
function unquote(value: string): string {
  const quote = value[0];
  if (
    (quote === '"' || quote === "'") &&
    value.endsWith(quote) &&
    !value.slice(1, -1).includes(quote)
  ) {
    return value.slice(1, -1);
  }
  return value;
}

function parseLines(text: string): string[] {
  return text
    .split("\n")
    .map((line) => line.trim())
    .filter(Boolean);
}

function parsePairs(
  text: string,
  separator: "=" | ":",
): Record<string, string> {
  const pairs: Record<string, string> = {};
  for (const line of parseLines(text)) {
    const at = line.indexOf(separator);
    if (at > 0) {
      pairs[line.slice(0, at).trim()] = unquote(line.slice(at + 1).trim());
    }
  }
  return pairs;
}

function toServerConfig(form: FormState): Record<string, unknown> {
  const stdio = form.transport === "stdio";
  return {
    transport: form.transport,
    enabled: form.enabled,
    ...(stdio
      ? {
          command: form.command.trim(),
          args: parseLines(form.argsText),
          env: parsePairs(form.envText, "="),
        }
      : {
          url: form.url.trim(),
          headers: parsePairs(form.headersText, ":"),
        }),
    timeoutSecs: form.timeoutSecs,
    maxRetries: form.maxRetries,
  };
}

/** 把 env / headers 对象拼回多行文本（`KEY=VALUE` / `KEY: VALUE`），只取字符串值。 */
function pairsToText(record: Record<string, unknown>, sep: "=" | ":"): string {
  const gap = sep === ":" ? ": " : "=";
  return Object.entries(record)
    .filter((entry): entry is [string, string] => typeof entry[1] === "string")
    .map(([key, value]) => `${key}${gap}${value}`)
    .join("\n");
}

/**
 * `toServerConfig` 的逆向：从磁盘上的原始配置预填表单。配置是手写 JSON，字段可能
 * 缺、类型可能不对、甚至根本不是对象 —— 逐项判类型，缺的当默认，绝不把面板打崩。
 */
function formFromConfig(name: string, value: unknown): FormState {
  const record =
    typeof value === "object" && value !== null
      ? (value as Record<string, unknown>)
      : {};
  const transport: Transport =
    record.transport === "sse" || record.transport === "streamable_http"
      ? record.transport
      : "stdio";
  const args = Array.isArray(record.args)
    ? record.args.filter((arg): arg is string => typeof arg === "string")
    : [];
  const env =
    typeof record.env === "object" && record.env !== null
      ? (record.env as Record<string, unknown>)
      : {};
  const headers =
    typeof record.headers === "object" && record.headers !== null
      ? (record.headers as Record<string, unknown>)
      : {};

  return {
    name,
    transport,
    enabled: record.enabled !== false,
    command: typeof record.command === "string" ? record.command : "",
    argsText: args.join("\n"),
    envText: pairsToText(env, "="),
    url: typeof record.url === "string" ? record.url : "",
    headersText: pairsToText(headers, ":"),
    timeoutSecs:
      typeof record.timeoutSecs === "number" ? record.timeoutSecs : 30,
    maxRetries: typeof record.maxRetries === "number" ? record.maxRetries : 3,
  };
}

/** 挑出不在 KNOWN_KEYS 的额外字段（description 等），编辑时原样合并回去。 */
function extraFields(value: unknown): Record<string, unknown> {
  if (typeof value !== "object" || value === null) return {};
  const out: Record<string, unknown> = {};
  for (const [key, val] of Object.entries(value as Record<string, unknown>)) {
    if (!KNOWN_KEYS.has(key)) out[key] = val;
  }
  return out;
}

/** 编辑态传入正在改的 server（名称 + 原始配置值）；新建态为 null。 */
export interface McpEditing {
  name: string;
  value: unknown;
}

interface McpServerFormProps {
  scope: ResourceScope;
  config: McpConfig;
  editing: McpEditing | null;
  onCancel: () => void;
  onDone: () => void;
}

function McpServerForm({
  scope,
  config,
  editing,
  onCancel,
  onDone,
}: McpServerFormProps) {
  const queryClient = useQueryClient();
  const [form, setForm] = useState<FormState>(() =>
    editing ? formFromConfig(editing.name, editing.value) : EMPTY_FORM,
  );

  const set = <K extends keyof FormState>(key: K, value: FormState[K]) =>
    setForm((prev) => ({ ...prev, [key]: value }));

  const isEdit = editing !== null;
  // 编辑态名称固定为原键；新建态取表单输入。
  const name = isEdit ? editing.name : form.name.trim();
  const nameError =
    isEdit || name === ""
      ? null
      : config.mcpServers[name] !== undefined
        ? "该名称已存在"
        : null;
  const requiredMissing =
    form.transport === "stdio"
      ? form.command.trim() === ""
      : form.url.trim() === "";

  const save = useMutation({
    mutationFn: (server: Record<string, unknown>) =>
      updateMcpConfig(scope, {
        ...config,
        mcpServers: { ...config.mcpServers, [name]: server },
      }),
    onSuccess: () => {
      void queryClient.invalidateQueries({
        queryKey: ["mcp", scope.teamId, scope.wsId],
      });
      // agent 编辑器的 MCP 候选也读这份配置，扇出刷新一次。
      void queryClient.invalidateQueries({ queryKey: ["team"] });
      toast.success(
        isEdit ? `已更新 MCP server「${name}」` : `已添加 MCP server「${name}」`,
      );
      onDone();
    },
    onError: (error) => toast.error(errorText(error)),
  });

  return (
    <form
      className="space-y-3"
      onSubmit={(event) => {
        event.preventDefault();
        const base = toServerConfig(form);
        // 编辑态把额外字段垫在底下，建模字段覆盖其上；切 transport 时另一侧字段
        // 由 toServerConfig 自然不产出，不会残留。
        save.mutate(isEdit ? { ...extraFields(editing.value), ...base } : base);
      }}
    >
      <label className="block space-y-1">
        <span className="text-caption font-medium text-ink-faint">
          {isEdit ? "名称" : "名称（必填）"}
        </span>
        <Input
          value={name}
          onChange={(event) => set("name", event.target.value)}
          placeholder="my-mcp-server"
          disabled={save.isPending || isEdit}
          autoComplete="off"
          spellCheck={false}
          className="h-8 font-mono text-xs"
        />
      </label>
      {isEdit ? (
        <p className="text-caption text-ink-faint">
          名称不可修改，agent 按名引用。
        </p>
      ) : (
        nameError && (
          <p className="text-caption font-medium text-danger">{nameError}</p>
        )
      )}

      <div className="space-y-1">
        <span className="text-caption font-medium text-ink-faint">
          传输类型
        </span>
        <Select
          value={form.transport}
          onValueChange={(value) => {
            const transport = value as Transport;
            // 切换形态时清掉另一侧的字段，免得旧值跟着提交。
            setForm((prev) => ({
              ...prev,
              transport,
              ...(transport === "stdio"
                ? { url: "", headersText: "" }
                : { command: "", argsText: "", envText: "" }),
            }));
          }}
        >
          <SelectTrigger className="h-8 w-full" aria-label="传输类型">
            <SelectValue />
          </SelectTrigger>
          <SelectContent>
            {(Object.keys(TRANSPORT_LABELS) as Transport[]).map((transport) => (
              <SelectItem key={transport} value={transport}>
                {TRANSPORT_LABELS[transport]}
              </SelectItem>
            ))}
          </SelectContent>
        </Select>
      </div>

      <div className="flex items-center gap-2">
        <Switch
          id="mcp-enabled"
          checked={form.enabled}
          onCheckedChange={(checked) => set("enabled", checked)}
          size="sm"
        />
        <label
          htmlFor="mcp-enabled"
          className="text-caption font-medium text-ink-faint"
        >
          启用
        </label>
      </div>

      {form.transport === "stdio" ? (
        <>
          <label className="block space-y-1">
            <span className="text-caption font-medium text-ink-faint">
              命令（必填）
            </span>
            <Input
              value={form.command}
              onChange={(event) => set("command", event.target.value)}
              placeholder="npx 或可执行文件路径"
              disabled={save.isPending}
              autoComplete="off"
              spellCheck={false}
              className="h-8 font-mono text-xs"
            />
          </label>
          <label className="block space-y-1">
            <span className="text-caption font-medium text-ink-faint">
              参数（每行一个）
            </span>
            <Textarea
              value={form.argsText}
              onChange={(event) => set("argsText", event.target.value)}
              placeholder={"-y\n@scope/server\n--port=8080"}
              disabled={save.isPending}
              spellCheck={false}
              className="min-h-[64px] font-mono text-mono-sm"
            />
          </label>
          <label className="block space-y-1">
            <span className="text-caption font-medium text-ink-faint">
              环境变量（KEY=VALUE，每行一个）
            </span>
            <Textarea
              value={form.envText}
              onChange={(event) => set("envText", event.target.value)}
              placeholder={"NODE_ENV=production\nDEBUG=true"}
              disabled={save.isPending}
              spellCheck={false}
              className="min-h-[64px] font-mono text-mono-sm"
            />
          </label>
        </>
      ) : (
        <>
          <label className="block space-y-1">
            <span className="text-caption font-medium text-ink-faint">
              URL（必填）
            </span>
            <Input
              value={form.url}
              onChange={(event) => set("url", event.target.value)}
              placeholder="http://localhost:8000/mcp"
              disabled={save.isPending}
              autoComplete="off"
              spellCheck={false}
              className="h-8 font-mono text-xs"
            />
          </label>
          <label className="block space-y-1">
            <span className="text-caption font-medium text-ink-faint">
              Headers（KEY: VALUE，每行一个）
            </span>
            <Textarea
              value={form.headersText}
              onChange={(event) => set("headersText", event.target.value)}
              placeholder={"Authorization: Bearer token\nX-API-Key: abc123"}
              disabled={save.isPending}
              spellCheck={false}
              className="min-h-[64px] font-mono text-mono-sm"
            />
          </label>
        </>
      )}

      <div className="grid grid-cols-2 gap-3">
        <label className="block space-y-1">
          <span className="text-caption font-medium text-ink-faint">
            超时（秒）
          </span>
          <Input
            type="number"
            min={1}
            max={300}
            value={form.timeoutSecs}
            onChange={(event) =>
              set("timeoutSecs", Number(event.target.value) || 30)
            }
            disabled={save.isPending}
            className="h-8 font-mono text-xs"
          />
        </label>
        <label className="block space-y-1">
          <span className="text-caption font-medium text-ink-faint">
            最大重试次数
          </span>
          <Input
            type="number"
            min={0}
            max={10}
            value={form.maxRetries}
            onChange={(event) =>
              set("maxRetries", Number(event.target.value) || 3)
            }
            disabled={save.isPending}
            className="h-8 font-mono text-xs"
          />
        </label>
      </div>

      <DialogFooter>
        <Button
          type="button"
          variant="ghost"
          size="sm"
          disabled={save.isPending}
          onClick={onCancel}
        >
          取消
        </Button>
        <Button
          type="submit"
          size="sm"
          disabled={
            save.isPending ||
            name === "" ||
            nameError !== null ||
            requiredMissing
          }
        >
          {isEdit ? "保存" : "添加"}
        </Button>
      </DialogFooter>
    </form>
  );
}

interface McpServerDialogProps {
  scope: ResourceScope;
  config: McpConfig;
  open: boolean;
  onOpenChange: (open: boolean) => void;
  /** 给了就是编辑该 server，否则是新建。 */
  editing?: McpEditing | null;
}

export function McpServerDialog({
  scope,
  config,
  open,
  onOpenChange,
  editing = null,
}: McpServerDialogProps) {
  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="max-h-[85vh] overflow-y-auto">
        <DialogHeader>
          <DialogTitle>
            {editing ? `编辑 MCP server「${editing.name}」` : "添加 MCP server"}
          </DialogTitle>
          <DialogDescription>
            {editing
              ? "查看并修改连接参数，保存后写回团队的 mcpconfig.json。"
              : "配置 MCP 服务器连接参数，添加后会立即写入团队的 mcpconfig.json。"}
          </DialogDescription>
        </DialogHeader>
        {/* 表单状态放在 DialogContent 里：关掉即卸载。key 按 server 名区分，
            切换不同 server / 新建↔编辑时重新挂载，预填干净的一份。 */}
        <McpServerForm
          key={editing?.name ?? "new"}
          scope={scope}
          config={config}
          editing={editing}
          onCancel={() => onOpenChange(false)}
          onDone={() => onOpenChange(false)}
        />
      </DialogContent>
    </Dialog>
  );
}
