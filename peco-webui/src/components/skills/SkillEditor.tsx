// Skill 编辑/查看：SKILL.md 与 Tier-3 资源文件同屏编辑。
//
// 从老 webui 的 SkillEditPage 移植：docs 按文件各自持有缓冲、三视图
// （分栏/源码/预览）、窄屏目录 Sheet、按文件记忆滚动与选区、脏标记与 ⌘S。
// 差异只在入口与主题：这里嵌在团队配置页的 skills tab 里，请求按 `scope`
// 认团队能力根，保存后回写 React Query 缓存。

import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from "react";
import { useQueryClient } from "@tanstack/react-query";
import { AlertCircle, FileCode2, FolderTree, Lock } from "lucide-react";
import { toast } from "sonner";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Sheet, SheetContent, SheetTitle } from "@/components/ui/sheet";
import { Skeleton } from "@/components/ui/skeleton";
import { BackButton } from "@/components/common/BackButton";
import { ErrorBoundary } from "@/components/common/ErrorBoundary";
import { MarkdownRenderer } from "@/components/chat/MarkdownRenderer";
import { CodeEditor } from "@/components/skills/CodeEditor";
import { SkillFilePanel } from "@/components/skills/SkillFilePanel";
import { SkillFileTree } from "@/components/skills/SkillFileTree";
import { SplitHandle } from "@/components/skills/SplitHandle";
import {
  getSkillMd,
  listSkillFiles,
  readSkillFile,
  saveSkill,
} from "@/api/skills";
import { errorText, type ResourceScope } from "@/lib/api";
import { languageOf } from "@/lib/codeLanguage";
import { splitFrontmatter } from "@/lib/frontmatter";
import { formatBytes } from "@/lib/format";
import type { SkillFile } from "@/types/skill";

type ViewMode = "split" | "source" | "preview";

/** SKILL.md 在缓冲区表里的键，与后端清单中的资源文件路径天然不冲突。 */
const SKILL_MD = "SKILL.md";
/** 双栏下限：再窄源码栏只剩 74 字符/行，不如单栏给足宽度。 */
const SPLIT_MIN_WIDTH = 860;
/** 常驻文件栏阈值：加 241px 栏后源码内容仍 ≥700 的最小容器宽。 */
const RAIL_MIN_WIDTH = 1280;
const PREVIEW_DEBOUNCE_MS = 250;
/** 分栏可拖拽后预览栏的收窄下限：再窄 Markdown 的代码块与表格就压成一列字。 */
const PREVIEW_MIN_WIDTH = 320;
/** 源码栏下限：低于 420 宽只剩 60 余字符，拖窄了不如切回单栏。 */
const SOURCE_MIN_WIDTH = 420;
/** 分隔线的布局占位（1px 视觉线撑在 6px 里）；算预览上限时要扣掉它。 */
const HANDLE_WIDTH = 6;

const VIEW_OPTIONS: { mode: ViewMode; label: string; testId: string }[] = [
  { mode: "split", label: "分栏", testId: "mode-split" },
  { mode: "source", label: "源码", testId: "mode-source" },
  { mode: "preview", label: "预览", testId: "mode-preview" },
];

function clamp(value: number, min: number, max: number): number {
  return Math.min(Math.max(value, min), max);
}

/**
 * 分栏几何：入参是分栏行（源码 + 热区 + 预览）的宽度，不是外层容器宽——常驻文件
 * 栏不在分栏行里，拿容器宽算上限会让预览把源码栏压到 SOURCE_MIN_WIDTH 以下。
 *
 * 默认宽度沿用分隔线可拖之前的观感——约占分栏行 45%，窄屏收到 380、宽屏封顶
 * 560（1200 下即 540），最后夹进 [min, max]，极窄时分栏行也不给出越界的默认值。
 */
export function previewBounds(layoutWidth: number): {
  min: number;
  max: number;
  defaultWidth: number;
} {
  const min = PREVIEW_MIN_WIDTH;
  const max = Math.max(min, layoutWidth - SOURCE_MIN_WIDTH - HANDLE_WIDTH);
  const defaultWidth = clamp(
    clamp(Math.round(layoutWidth * 0.45), 380, 560),
    min,
    max,
  );
  return { min, max, defaultWidth };
}

/** 单个文件的编辑缓冲；`saved` 保留磁盘值，用于脏标记与保存后回写。 */
interface Doc {
  content: string;
  saved: string;
  truncated: boolean;
}

/** frontmatter 是元信息不是正文：单独展示，别让 Markdown 把它渲染成标题。 */
function FrontmatterBlock({ content }: { content: string }) {
  return (
    <div
      data-testid="frontmatter-block"
      className="mb-4 rounded-md border border-line bg-rail/50"
    >
      <div className="flex items-center gap-1.5 border-b border-line px-3 py-1.5 text-[11px] text-ink-faint">
        <FileCode2 className="size-3.5 shrink-0" aria-hidden="true" />
        元信息（frontmatter）
      </div>
      <pre className="max-h-40 min-w-0 overflow-auto px-3 py-2 font-mono text-[11px] leading-4 whitespace-pre-wrap break-words text-ink-muted">
        {content}
      </pre>
    </div>
  );
}

function PreviewError() {
  return (
    <div className="flex items-center gap-2 py-2 text-sm text-danger">
      <AlertCircle className="size-4 shrink-0" />
      预览渲染失败，源码仍可编辑
    </div>
  );
}

interface SkillEditorProps {
  scope: ResourceScope;
  name: string;
  /** 返回卡片列表；有未保存改动时调用方由本组件先确认。 */
  onBack: () => void;
}

export function SkillEditor({ scope, name, onBack }: SkillEditorProps) {
  const queryClient = useQueryClient();
  // 调用方每次渲染都可能给出新的 scope 对象；effects 只该在「哪个团队 / 哪个
  // 空间」变化时重跑，否则一次 setState 就会重取一遍 SKILL.md。
  const { teamId, wsId } = scope;
  const requestScope = useMemo<ResourceScope>(
    () => ({ teamId, wsId }),
    [teamId, wsId],
  );
  const [skill, setSkill] = useState<{ name: string; content: string } | null>(
    null,
  );
  const [loadFailed, setLoadFailed] = useState(false);
  const [loadKey, setLoadKey] = useState(0);
  const [docs, setDocs] = useState<Record<string, Doc>>({});
  const [activePath, setActivePath] = useState(SKILL_MD);
  const [saving, setSaving] = useState(false);
  const [saveError, setSaveError] = useState<string | null>(null);
  const [mode, setMode] = useState<ViewMode | null>(null);
  const [previewContent, setPreviewContent] = useState("");
  const [containerWidth, setContainerWidth] = useState(0);
  /** 分栏行本身的宽度；首帧未量到时为 0，由调用处退回容器宽。 */
  const [splitWidth, setSplitWidth] = useState(0);
  /** 用户拖到的预览宽度；null 表示还没拖过，跟随容器默认值。 */
  const [previewWidth, setPreviewWidth] = useState<number | null>(null);
  const [files, setFiles] = useState<SkillFile[]>([]);
  const [filesLoading, setFilesLoading] = useState(true);
  const [filesError, setFilesError] = useState(false);
  const [filesReloadKey, setFilesReloadKey] = useState(0);
  const [railCollapsed, setRailCollapsed] = useState(false);
  const [dirSheetOpen, setDirSheetOpen] = useState(false);
  const [fileLoading, setFileLoading] = useState(false);
  const [fileFailed, setFileFailed] = useState(false);
  const [fileReloadKey, setFileReloadKey] = useState(0);

  const containerRef = useRef<HTMLDivElement>(null);
  const splitObserverRef = useRef<ResizeObserver | null>(null);
  const textareaRef = useRef<HTMLTextAreaElement>(null);
  const previewRef = useRef<HTMLDivElement>(null);
  const savedScroll = useRef({ source: 0, preview: 0 });
  const savedSelection = useRef<{ start: number; end: number } | null>(null);
  /** 每个文件各自的滚动位置与选区，切换回来时还原。 */
  const perFile = useRef<
    Record<string, { scroll: number; start: number; end: number }>
  >({});
  /** 本次进入文件是否已恢复过滚动/选区；`loaded` 标记内容是否已到位。 */
  const restored = useRef<{ path: string; loaded: boolean } | null>(null);

  const skillDoc = docs[SKILL_MD];
  const activeDoc = docs[activePath];

  // 技能身份变了（换卡 / 换空间）就把所有缓冲清干净，避免把上一个技能的
  // 草稿带进来。
  useEffect(() => {
    let cancelled = false;
    setSkill(null);
    setLoadFailed(false);
    setDocs({});
    setActivePath(SKILL_MD);
    setPreviewContent("");
    setMode(null);
    setSaveError(null);
    setRailCollapsed(false);
    setDirSheetOpen(false);
    setFiles([]);
    setFileFailed(false);
    setSaving(false);
    perFile.current = {};
    restored.current = null;

    getSkillMd(requestScope, name)
      .then((detail) => {
        if (cancelled) return;
        setSkill(detail);
        setDocs({
          [SKILL_MD]: {
            content: detail.content,
            saved: detail.content,
            truncated: false,
          },
        });
        // 首屏直接渲染正文，避免防抖窗口里先闪一帧空态。
        setPreviewContent(detail.content);
      })
      .catch((error) => {
        if (cancelled) return;
        setLoadFailed(true);
        toast.error(errorText(error));
      });

    return () => {
      cancelled = true;
    };
  }, [requestScope, name, loadKey]);

  useEffect(() => {
    let cancelled = false;
    setFilesLoading(true);
    setFilesError(false);
    listSkillFiles(requestScope, name)
      .then((data) => {
        if (!cancelled) setFiles(data.files);
      })
      .catch(() => {
        if (!cancelled) setFilesError(true);
      })
      .finally(() => {
        if (!cancelled) setFilesLoading(false);
      });
    return () => {
      cancelled = true;
    };
  }, [requestScope, name, filesReloadKey]);

  // 资源文件按需加载：只有真正打开时才请求，避免一次拉 19 个文件。
  // SKILL.md 由 getSkillMd 装载，不能走这里，否则会与首屏请求竞争覆盖缓冲。
  useEffect(() => {
    if (activePath === SKILL_MD || activeDoc) return;
    let cancelled = false;
    setFileLoading(true);
    setFileFailed(false);
    readSkillFile(requestScope, name, activePath)
      .then((data) => {
        if (cancelled) return;
        setDocs((prev) => ({
          ...prev,
          [data.path]: {
            content: data.content,
            saved: data.content,
            truncated: data.truncated,
          },
        }));
      })
      .catch(() => {
        if (!cancelled) setFileFailed(true);
      })
      .finally(() => {
        if (!cancelled) setFileLoading(false);
      });
    return () => {
      cancelled = true;
    };
  }, [requestScope, name, activePath, activeDoc, fileReloadKey]);

  // 容器宽决定「分栏」是否可用；视口宽不可靠（侧栏展开/收起差 176px）。
  useLayoutEffect(() => {
    const el = containerRef.current;
    if (!el) return;
    setContainerWidth(el.getBoundingClientRect().width);
    const observer = new ResizeObserver((entries) => {
      setContainerWidth(entries[0].contentRect.width);
    });
    observer.observe(el);
    return () => observer.disconnect();
  }, []);

  // 分栏行要等 SKILL.md 到位才挂载，effect 首次运行拿不到节点，所以测量挂在 ref
  // 回调上：挂载即量、换技能重挂即重量，文件栏出现或窗口缩放都跟着 ResizeObserver 变。
  const measureSplitRow = useCallback((el: HTMLDivElement | null) => {
    splitObserverRef.current?.disconnect();
    splitObserverRef.current = null;
    if (!el) return;
    setSplitWidth(el.getBoundingClientRect().width);
    const observer = new ResizeObserver((entries) => {
      setSplitWidth(entries[0].contentRect.width);
    });
    observer.observe(el);
    splitObserverRef.current = observer;
  }, []);

  useEffect(() => () => splitObserverRef.current?.disconnect(), []);

  // 预览只跟随 SKILL.md；编辑脚本时不需要渲染 Markdown。
  useEffect(() => {
    const content = skillDoc?.content ?? "";
    if (!content.trim()) {
      setPreviewContent(content);
      return;
    }
    const timer = window.setTimeout(
      () => setPreviewContent(content),
      PREVIEW_DEBOUNCE_MS,
    );
    return () => window.clearTimeout(timer);
  }, [skillDoc?.content]);

  const splitAvailable = containerWidth >= SPLIT_MIN_WIDTH;
  const railAvailable = containerWidth >= RAIL_MIN_WIDTH && !railCollapsed;
  const isSkillMd = activePath === SKILL_MD;
  const activeMode: ViewMode =
    mode === "split" && !splitAvailable
      ? "source"
      : (mode ?? (splitAvailable ? "split" : "source"));
  // 代码文件没有 Markdown 预览，源码独占。
  const effectiveMode: ViewMode = isSkillMd ? activeMode : "source";

  // 没有分栏行（单栏、加载中）时才退回外层宽，避免首帧先按 320 渲染再跳到默认值。
  const layoutWidth = splitWidth || containerWidth;
  const {
    min: previewMin,
    max: previewMax,
    defaultWidth: previewDefault,
  } = previewBounds(layoutWidth);
  // 记的是绝对宽度，但每次渲染都按当前分栏行重新 clamp：文件栏出现或窗口变窄时
  // 预览自己收回来，不会把源码栏挤出可视区。
  const effectivePreviewWidth = clamp(
    previewWidth ?? previewDefault,
    previewMin,
    previewMax,
  );

  const writableOf = (path: string): boolean => {
    if (path === SKILL_MD) return true;
    return files.find((file) => file.path === path)?.writable ?? false;
  };
  const canEdit = writableOf(activePath) && !activeDoc?.truncated;
  const dirty = !!activeDoc && activeDoc.content !== activeDoc.saved;
  const dirtyPaths = Object.entries(docs)
    .filter(([, doc]) => doc.content !== doc.saved)
    .map(([path]) => path);
  const anyDirty = dirtyPaths.length > 0;

  // display:none 会把滚动位置归零，切换视图后按保存值写回。
  useLayoutEffect(() => {
    const source = textareaRef.current;
    if (source && effectiveMode !== "preview") {
      const selection = savedSelection.current;
      if (selection) source.setSelectionRange(selection.start, selection.end);
      source.scrollTop = savedScroll.current.source;
    }
    const preview = previewRef.current;
    if (preview && effectiveMode !== "source") {
      preview.scrollTop = savedScroll.current.preview;
    }
  }, [effectiveMode]);

  // 切换文件时记住上一份缓冲的滚动与选区，回来后原样恢复。
  // activeDoc 每次击键都是新对象，不能当作恢复的触发条件：同一文件只恢复一次。
  // 内容异步到位前 textarea 还没有对应文本，那次不记完成，等加载后再补一次。
  useLayoutEffect(() => {
    const source = textareaRef.current;
    const saved = perFile.current[activePath];
    if (!source || !saved) return;
    const done = restored.current;
    if (done?.path === activePath && (done.loaded || !activeDoc)) return;
    source.scrollTop = saved.scroll;
    source.setSelectionRange(saved.start, saved.end);
    restored.current = { path: activePath, loaded: Boolean(activeDoc) };
  }, [activePath, isSkillMd, activeDoc]);

  const rememberState = () => {
    const source = textareaRef.current;
    // 预览态 textarea 被 display:none，scrollTop 读出来恒为 0，不能拿它覆盖已记的位。
    if (source && effectiveMode !== "preview") {
      perFile.current[activePath] = {
        scroll: source.scrollTop,
        start: source.selectionStart,
        end: source.selectionEnd,
      };
      savedScroll.current.source = source.scrollTop;
      savedSelection.current = {
        start: source.selectionStart,
        end: source.selectionEnd,
      };
    } else if (!source && activePath === SKILL_MD) {
      savedScroll.current.source = 0;
    }
    const preview = previewRef.current;
    if (preview && effectiveMode !== "source") {
      savedScroll.current.preview = preview.scrollTop;
    }
  };

  useEffect(() => {
    if (!anyDirty) return;
    const handler = (event: BeforeUnloadEvent) => {
      event.preventDefault();
      event.returnValue = "";
    };
    window.addEventListener("beforeunload", handler);
    return () => window.removeEventListener("beforeunload", handler);
  }, [anyDirty]);

  const handleSave = useCallback(async () => {
    if (!activeDoc || !canEdit) return;
    if (isSkillMd && !activeDoc.content.trim()) return;
    setSaving(true);
    setSaveError(null);
    try {
      if (isSkillMd) {
        await saveSkill(requestScope, name, activeDoc.content);
        // 描述住在 frontmatter 里：正文一改可能连描述一起改，列表也要重取。
        void queryClient.invalidateQueries({
          queryKey: ["skills", teamId, wsId],
        });
      } else {
        // 带 SKILL.md 的磁盘版本：后端每次 upsert 都要校验 frontmatter，
        // 传 saved 而非草稿，避免存脚本时顺手提交未确认的 SKILL.md 改动。
        if (!skillDoc) throw new Error("SKILL.md 尚未加载");
        await saveSkill(requestScope, name, skillDoc.saved, [
          { path: activePath, content: activeDoc.content },
        ]);
      }
      setDocs((prev) => ({
        ...prev,
        [activePath]: { ...prev[activePath], saved: prev[activePath].content },
      }));
      toast.success(`${activePath} 已保存`);
    } catch (error) {
      setSaveError(errorText(error));
      toast.error("保存失败");
    } finally {
      setSaving(false);
    }
  }, [
    activeDoc,
    activePath,
    canEdit,
    isSkillMd,
    name,
    queryClient,
    skillDoc,
    requestScope,
    teamId,
    wsId,
  ]);

  useEffect(() => {
    const handler = (event: KeyboardEvent) => {
      if (
        !(event.metaKey || event.ctrlKey) ||
        event.key.toLowerCase() !== "s"
      ) {
        return;
      }
      event.preventDefault();
      if (saving) return;
      void handleSave();
    };
    window.addEventListener("keydown", handler);
    return () => window.removeEventListener("keydown", handler);
  }, [handleSave, saving]);

  const handleBack = useCallback(() => {
    if (anyDirty && !window.confirm("有未保存的修改，确定离开？")) return;
    onBack();
  }, [anyDirty, onBack]);

  const switchMode = (next: ViewMode) => {
    if (next === "split" && !splitAvailable) return;
    rememberState();
    setMode(next);
  };

  const openFile = (file: SkillFile) => {
    if (file.kind === "binary") return;
    if (file.path === activePath) return;
    rememberState();
    restored.current = null;
    setActivePath(file.path);
  };

  const openSkillMd = () => {
    if (activePath === SKILL_MD) return;
    rememberState();
    restored.current = null;
    setActivePath(SKILL_MD);
  };

  const activeContent = activeDoc?.content ?? "";
  const lineCount = activeContent ? activeContent.split("\n").length : 0;
  const byteLength = new TextEncoder().encode(activeContent).length;
  const language = useMemo(
    () => (isSkillMd ? "markdown" : languageOf(activePath)),
    [activePath, isSkillMd],
  );

  const { frontmatter, body } = splitFrontmatter(previewContent);

  const docMeta = `${activePath} · ${lineCount} 行 · ${formatBytes(byteLength)}`;
  const title = skill?.name ?? name;

  return (
    <div
      ref={containerRef}
      className="@container/skill flex h-full min-h-0 flex-col"
    >
      {skill === null ? (
        loadFailed ? (
          <div className="flex h-full flex-col items-start gap-3 p-4">
            <div className="flex items-center gap-1.5 text-sm text-danger">
              <AlertCircle className="size-4 shrink-0" />
              加载 Skill 失败
            </div>
            <div className="flex gap-2">
              <Button
                size="sm"
                variant="secondary"
                onClick={() => setLoadKey((key) => key + 1)}
              >
                重试
              </Button>
              <Button size="sm" variant="ghost" onClick={onBack}>
                返回列表
              </Button>
            </div>
          </div>
        ) : (
          <div className="h-full min-h-0 overflow-hidden">
            <Skeleton className="h-full w-full" />
          </div>
        )
      ) : (
        <>
          <header
            data-testid="action-bar"
            className="flex h-topbar shrink-0 items-center gap-2 border-b border-line px-2"
          >
            <BackButton label="返回列表" onClick={handleBack} />
            <span className="min-w-0 flex-1 truncate font-mono text-sm text-ink">
              {title}
            </span>
            {anyDirty && (
              <span className="shrink-0 text-xs text-warn">
                ●未保存
                {!dirty && (
                  <span className="text-ink-faint">（当前文件已保存）</span>
                )}
              </span>
            )}
            <Button variant="ghost" size="xs" onClick={handleBack}>
              取消
            </Button>
            <Button
              size="xs"
              onClick={() => void handleSave()}
              disabled={!dirty || !canEdit || saving}
              title={canEdit ? "保存当前文件（⌘S）" : "该文件不可写"}
            >
              {saving ? "保存中…" : "保存修改"}
            </Button>
          </header>

          {saveError !== null && (
            <p className="shrink-0 border-b border-line bg-panel px-3 py-1 text-caption font-medium text-danger">
              {saveError}
            </p>
          )}

          <div className="flex min-h-0 flex-1 overflow-hidden">
            {railAvailable && (
              <SkillFilePanel
                count={files.length + 1}
                onCollapse={() => setRailCollapsed(true)}
              >
                <SkillFileTree
                  files={files}
                  loading={filesLoading}
                  error={filesError}
                  onRetry={() => setFilesReloadKey((key) => key + 1)}
                  onOpenFile={openFile}
                  onOpenSkillMd={openSkillMd}
                  activePath={activePath}
                  dirtyPaths={dirtyPaths}
                />
              </SkillFilePanel>
            )}

            <div className="flex min-w-0 flex-1 flex-col">
              <div className="flex h-9 shrink-0 items-center justify-between gap-3 border-b border-line px-3">
                <div className="flex min-w-0 items-center gap-2">
                  {!railAvailable && (
                    <Button
                      type="button"
                      size="xs"
                      variant="ghost"
                      className="gap-1 text-ink-faint"
                      onClick={() => {
                        if (containerWidth >= RAIL_MIN_WIDTH) {
                          setRailCollapsed(false);
                        } else {
                          setDirSheetOpen(true);
                        }
                      }}
                      aria-expanded={false}
                      aria-controls="skill-files"
                      title={`浏览文件（${files.length + 1}）`}
                      data-testid="file-tree-toggle"
                    >
                      <FolderTree className="size-3.5" />
                      文件
                    </Button>
                  )}
                  {isSkillMd ? (
                    <div
                      role="group"
                      aria-label="编辑器视图"
                      className="inline-flex rounded-lg bg-line/40 p-[3px]"
                    >
                      {VIEW_OPTIONS.map((option) => {
                        const disabled =
                          option.mode === "split" && !splitAvailable;
                        return (
                          <Button
                            key={option.mode}
                            type="button"
                            size="xs"
                            variant={
                              activeMode === option.mode ? "secondary" : "ghost"
                            }
                            className="h-6 px-2.5"
                            data-testid={option.testId}
                            aria-pressed={activeMode === option.mode}
                            disabled={disabled}
                            title={disabled ? "窗口需要更宽" : undefined}
                            onClick={() => switchMode(option.mode)}
                          >
                            {option.label}
                          </Button>
                        );
                      })}
                    </div>
                  ) : null}
                  {!canEdit && (
                    <Badge variant="secondary" className="gap-1">
                      <Lock className="size-3" />
                      只读
                    </Badge>
                  )}
                </div>
                <span
                  data-testid="doc-meta"
                  className="hidden max-w-[50%] shrink-0 truncate text-xs text-ink-faint tabular-nums @min-[520px]/skill:inline"
                >
                  {docMeta}
                </span>
              </div>

              <div
                ref={measureSplitRow}
                data-testid="split-row"
                className="flex min-h-0 flex-1"
              >
                <div
                  data-pane="source"
                  hidden={effectiveMode === "preview"}
                  className="min-w-0 flex-1 overflow-hidden [scrollbar-gutter:stable]"
                >
                  {fileLoading && !activeDoc ? (
                    <div className="space-y-2 px-5 py-4">
                      {[92, 78, 86, 64, 74].map((w) => (
                        <Skeleton
                          key={w}
                          className="h-3"
                          style={{ width: `${w}%` }}
                        />
                      ))}
                    </div>
                  ) : fileFailed && !activeDoc ? (
                    <div className="space-y-3 px-5 py-4">
                      <div className="flex items-center gap-1.5 text-sm text-danger">
                        <AlertCircle className="size-4 shrink-0" />
                        读取 {activePath} 失败
                      </div>
                      <Button
                        type="button"
                        variant="secondary"
                        size="sm"
                        onClick={() => setFileReloadKey((key) => key + 1)}
                      >
                        重试
                      </Button>
                    </div>
                  ) : activeDoc ? (
                    <div
                      className={
                        isSkillMd && effectiveMode === "split"
                          ? "mx-auto h-full w-full max-w-[700px]"
                          : "h-full w-full"
                      }
                    >
                      <CodeEditor
                        key={activePath}
                        value={activeContent}
                        onChange={(next) =>
                          setDocs((prev) => ({
                            ...prev,
                            [activePath]: {
                              ...prev[activePath],
                              content: next,
                            },
                          }))
                        }
                        language={language}
                        readOnly={!canEdit}
                        ariaLabel={`${activePath} 内容`}
                        testId="code-editor"
                        textareaRef={textareaRef}
                      />
                    </div>
                  ) : null}
                </div>

                {isSkillMd && effectiveMode === "split" && (
                  <SplitHandle
                    width={effectivePreviewWidth}
                    min={previewMin}
                    max={previewMax}
                    defaultWidth={previewDefault}
                    onChange={setPreviewWidth}
                  />
                )}

                {isSkillMd && (
                  <div
                    data-pane="preview"
                    hidden={effectiveMode === "source"}
                    style={
                      effectiveMode === "split"
                        ? { width: effectivePreviewWidth }
                        : undefined
                    }
                    className={`overflow-y-auto bg-rail/40 px-5 py-4 [scrollbar-gutter:stable] ${
                      effectiveMode === "split" ? "shrink-0" : "min-w-0 flex-1"
                    }`}
                  >
                    <div
                      className={`mx-auto flex min-h-full w-full flex-col ${
                        effectiveMode === "split"
                          ? "max-w-[560px]"
                          : "max-w-[760px]"
                      }`}
                    >
                      {previewContent.trim() === "" ? (
                        <div className="my-auto max-w-[320px] self-center text-center text-sm text-ink-muted">
                          <p>还没有内容</p>
                          <p className="mt-1">
                            在左侧写 Markdown，这里会同步显示
                          </p>
                        </div>
                      ) : (
                        <ErrorBoundary
                          key={previewContent}
                          fallback={<PreviewError />}
                        >
                          {frontmatter !== null && (
                            <FrontmatterBlock content={frontmatter} />
                          )}
                          {body.trim() !== "" && (
                            <MarkdownRenderer content={body} />
                          )}
                        </ErrorBoundary>
                      )}
                    </div>
                  </div>
                )}
              </div>
            </div>
          </div>

          <Sheet open={dirSheetOpen} onOpenChange={setDirSheetOpen}>
            <SheetContent
              side="left"
              className="w-[280px] max-w-[85vw] gap-0 p-0"
              data-testid="file-tree-sheet"
            >
              <div className="flex h-topbar shrink-0 items-center gap-2 border-b border-line px-3 pr-10">
                <SheetTitle className="text-xs font-medium">文件</SheetTitle>
                <span className="ml-auto text-[11px] tabular-nums text-ink-faint">
                  {files.length + 1}
                </span>
              </div>
              <div className="min-h-0 flex-1 overflow-y-auto py-2 [overscroll-behavior:contain]">
                <SkillFileTree
                  files={files}
                  loading={filesLoading}
                  error={filesError}
                  density="sheet"
                  testId="file-tree-sheet-body"
                  onRetry={() => setFilesReloadKey((key) => key + 1)}
                  onOpenFile={(file) => {
                    setDirSheetOpen(false);
                    openFile(file);
                  }}
                  onOpenSkillMd={() => {
                    setDirSheetOpen(false);
                    openSkillMd();
                  }}
                  activePath={activePath}
                  dirtyPaths={dirtyPaths}
                />
              </div>
            </SheetContent>
          </Sheet>
        </>
      )}
    </div>
  );
}
