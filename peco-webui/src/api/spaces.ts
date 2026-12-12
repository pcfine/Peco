import { api, spaceScope } from "@/lib/api";
import type { SuccessResponse } from "@/types/common";
import type {
  CreateSpaceRequest,
  LiveTaskView,
  MemoryDocumentDetail,
  MemoryDocumentList,
  Space,
  SpaceArtifactList,
  SpaceConversation,
  SpaceFilesResponse,
  SpaceOpened,
  SpaceOverview,
  Task,
  TrashSpace,
} from "@/types/daemon";

export async function listSpaces(): Promise<Space[]> {
  const res = await api.get<Space[]>("/spaces", {
    // 已关闭的空间也留在列表里：关闭只表示实例不再打开，台账与历史仍指向它。
    params: { include_closed: true },
  });
  return res.data;
}

export async function getSpace(wsId: string): Promise<Space> {
  const res = await api.get<Space>(`/spaces/${encodeURIComponent(wsId)}`);
  return res.data;
}

/**
 * 取回该空间 `@master` 的唯一会话，没有才建。
 *
 * 幂等：打开集里重复点同一个空间不能建出第二条会话。`agent_name` 缺省即 `@master`，
 * 名字由后端/core 约定，前端不写死。
 */
export async function ensureSpaceConversation(
  wsId: string,
): Promise<SpaceConversation> {
  const res = await api.post<SpaceConversation>(
    `/spaces/${encodeURIComponent(wsId)}/conversation/ensure`,
    {},
    spaceScope(wsId),
  );
  return res.data;
}

/**
 * 清空该空间唯一会话的消息；会话行与已产出的成果都保留。
 *
 * 幂等：还没有会话的空间也回成功，调用方不必把「本来就干净」当成失败。
 * `agent_name` 缺省由后端补 `@master`，与 `ensure` 同一条约定。
 */
export async function clearSpaceConversation(
  wsId: string,
  agentName?: string,
): Promise<SuccessResponse> {
  const res = await api.post<SuccessResponse>(
    `/spaces/${encodeURIComponent(wsId)}/conversation/clear`,
    agentName ? { agent_name: agentName } : {},
    spaceScope(wsId),
  );
  return res.data;
}

export async function spaceOverview(wsId: string): Promise<SpaceOverview> {
  const res = await api.get<SpaceOverview>(
    `/spaces/${encodeURIComponent(wsId)}/overview`,
  );
  return res.data;
}

export async function spaceTasks(wsId: string): Promise<Task[]> {
  const res = await api.get<Task[]>(
    `/spaces/${encodeURIComponent(wsId)}/tasks`,
  );
  return res.data;
}

/**
 * 该空间 TaskHub 的实时快照；空间没打开是 409 `space_not_open`。
 *
 * 不把 409 翻译成空列表：空列表会让「Hub 不在」看起来像「开着但没任务」，
 * 在飞任务于是被显示成已完成。
 */
export async function spaceLiveTasks(wsId: string): Promise<LiveTaskView[]> {
  const res = await api.get<LiveTaskView[]>(
    `/spaces/${encodeURIComponent(wsId)}/tasks/live`,
  );
  return res.data;
}

/** 取消只转发给 Hub：已终态收到取消也是成功，真实终态靠回读 `/tasks/live` 决定。 */
export async function cancelSpaceTask(
  wsId: string,
  taskId: string,
): Promise<{ cancelled: boolean }> {
  const res = await api.post<{ cancelled: boolean }>(
    `/spaces/${encodeURIComponent(wsId)}/tasks/${encodeURIComponent(taskId)}/cancel`,
  );
  return res.data;
}

export async function spaceArtifacts(
  wsId: string,
  limit?: number,
): Promise<SpaceArtifactList> {
  const res = await api.get<SpaceArtifactList>(
    `/spaces/${encodeURIComponent(wsId)}/artifacts`,
    {
      params: limit ? { limit } : undefined,
    },
  );
  return res.data;
}

/** 记忆文档的检索条件；空串与 `null` 都表示「不加这一维过滤」。 */
export interface MemoryDocumentQuery {
  query?: string;
  category?: string;
  limit?: number;
  offset?: number;
}

/**
 * 当前空间的记忆文档清单。
 *
 * 409 `space_not_open` 不翻译成空列表：空列表会把「空间没实例」显示成
 * 「这个空间没有记忆」，而这两件事的下一步完全不同。
 */
export async function spaceMemoryDocuments(
  wsId: string,
  options: MemoryDocumentQuery = {},
): Promise<MemoryDocumentList> {
  const { query, category, limit, offset } = options;
  const res = await api.get<MemoryDocumentList>(
    `/spaces/${encodeURIComponent(wsId)}/memory/documents`,
    { params: { query, category, limit, offset } },
  );
  return res.data;
}

/** 单篇记忆的全文；跨空间访问与不存在同为 404，本空间之外的一律当不存在。 */
export async function spaceMemoryDocument(
  wsId: string,
  docId: string,
): Promise<MemoryDocumentDetail> {
  const res = await api.get<MemoryDocumentDetail>(
    `/spaces/${encodeURIComponent(wsId)}/memory/documents/${encodeURIComponent(docId)}`,
  );
  return res.data;
}

export async function createSpace(
  body: CreateSpaceRequest,
): Promise<SpaceOpened> {
  const res = await api.post<SpaceOpened>("/spaces", body);
  return res.data;
}

/**
 * 空间工作目录的只读浏览：`path` 缺省列根目录，指向文件则回正文。
 *
 * 越界或不存在统一是 400 `invalid_path`：前端只有「换一个路径」这一种反应，
 * 不需要区分是哪一种不合法。
 */
export async function spaceFiles(
  wsId: string,
  options: { path?: string; maxBytes?: number } = {},
): Promise<SpaceFilesResponse> {
  const { path, maxBytes } = options;
  const res = await api.get<SpaceFilesResponse>(
    `/spaces/${encodeURIComponent(wsId)}/files`,
    { params: { path, max_bytes: maxBytes } },
  );
  return res.data;
}

/**
 * 二进制取流地址：`<img>`/`<video>`/`<audio>` 的 src 直接指向它，不走 axios。
 *
 * `rev` 是 size+mtime 拼的版本参数：文件变了就换 URL 强制重取，没变则 URL
 * 稳定，浏览器走缓存/304，不随轮询重下。
 */
export function spaceFileContentUrl(
  wsId: string,
  path: string,
  options: { download?: boolean; rev?: string } = {},
): string {
  const params = [`path=${encodeURIComponent(path)}`];
  if (options.download) params.push("download=1");
  if (options.rev) params.push(`v=${encodeURIComponent(options.rev)}`);
  return `/api/spaces/${encodeURIComponent(wsId)}/files/content?${params.join("&")}`;
}

/**
 * 按 id 打开一个已索引的空间；已打开就原样返回。
 *
 * 路径里已经带 `ws_id`，请求体与 `X-Peco-Space` 都不需要 —— 要开的就是它自己。
 */
export async function openSpace(wsId: string): Promise<Space> {
  const res = await api.post<Space>(`/spaces/${encodeURIComponent(wsId)}/open`);
  return res.data;
}

/** 关闭空间；`force` 越过在飞门槛（409 `inflight_tasks` 之后的第二条路）。 */
export async function closeSpace(
  wsId: string,
  force = false,
): Promise<{ stopped: boolean }> {
  const res = await api.post<{ stopped: boolean }>(
    `/spaces/${encodeURIComponent(wsId)}/close`,
    {
      force,
    },
  );
  return res.data;
}

/**
 * 回收站上限：daemon 在移入后同步销毁最旧一条，不返回销毁了谁。
 * 前端只知道「满了」这件事，用来提示用户列表正在滚动淘汰。
 */
export const TRASH_CAPACITY = 100;

/** 回收站清单，按移入时间倒序（daemon 排好，前端不再排）。 */
export async function listTrashSpaces(): Promise<TrashSpace[]> {
  const res = await api.get<TrashSpace[]>("/spaces/trash");
  return res.data;
}

/**
 * 移入回收站：会话与记忆原样留着，只清掉目录里的 marker。
 *
 * `force` 越过在飞任务门槛（409 `inflight_tasks` 之后的第二条路），与关闭同一条语义。
 */
export async function trashSpace(
  wsId: string,
  force = false,
): Promise<{ trashed: true }> {
  const res = await api.delete<{ trashed: true }>(
    `/spaces/${encodeURIComponent(wsId)}`,
    { params: force ? { force } : undefined },
  );
  return res.data;
}

/**
 * 永久销毁：会话与记忆一并删掉，工作目录里的文件与台账保留。
 *
 * 与移入回收站是同一个路径上的另一条分支（`purge=true`），不是两种资源。
 */
export async function purgeSpace(
  wsId: string,
  force = false,
): Promise<{ purged: true }> {
  const res = await api.delete<{ purged: true }>(
    `/spaces/${encodeURIComponent(wsId)}`,
    { params: { purge: true, force: force || undefined } },
  );
  return res.data;
}

/** 恢复：清掉 `deleted_at`，建回 marker；恢复后仍是「已关闭」，进入该空间时自动打开。 */
export async function restoreSpace(
  wsId: string,
): Promise<{ restored: true; ws_id: string }> {
  const res = await api.post<{ restored: true; ws_id: string }>(
    `/spaces/${encodeURIComponent(wsId)}/restore`,
  );
  return res.data;
}
