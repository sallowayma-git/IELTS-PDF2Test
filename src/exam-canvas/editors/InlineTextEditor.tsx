import { useEffect, useLayoutEffect, useRef, useState } from "react";

// 原位文本编辑（计划 §9.3）。
//
// 不使用裸 contentEditable + document.execCommand。原因（计划 §9.3 列出的实际故障）：
// 中文输入法 composition 与 React rerender 冲突、光标跳动、粘贴富文本污染、
// DOM 与 React 状态分叉、浏览器 undo 与应用 undo 不一致、blur 前崩溃丢内容。
//
// 这里用一个继承字体/字号/行高、无边框的 auto-size textarea：视觉上仍是原位编辑，
// 聚焦时只多一个淡色 focus ring；学生模式的 DOM 里完全没有 textarea。
export function InlineTextEditor({
  value,
  ariaLabel,
  className,
  onCommit,
  onCancel,
  onToggleBold,
  bold = false
}: {
  value: string;
  ariaLabel: string;
  className?: string;
  onCommit: (next: string) => void;
  onCancel: () => void;
  onToggleBold?: (value: string, from: number, to: number) => void;
  bold?: boolean;
}) {
  const [draft, setDraft] = useState(value);
  const textarea = useRef<HTMLTextAreaElement>(null);
  // 输入法组合期间不提交，也不让外部 value 覆盖草稿。
  const composing = useRef(false);
  const committed = useRef(false);
  const [hasSelection, setHasSelection] = useState(false);
  const toggleBold = () => {
    const element = textarea.current;
    if (!element || composing.current || element.selectionStart === element.selectionEnd || !onToggleBold) return;
    committed.current = true;
    onToggleBold(element.value, element.selectionStart, element.selectionEnd);
  };

  useLayoutEffect(() => {
    const element = textarea.current;
    if (!element) return;
    element.focus();
    element.setSelectionRange(element.value.length, element.value.length);
  }, []);

  // 高度跟随内容，避免出现内部滚动条把长题干截断。
  useLayoutEffect(() => {
    const element = textarea.current;
    if (!element) return;
    element.style.height = "auto";
    element.style.height = `${element.scrollHeight}px`;
  }, [draft]);

  useEffect(() => {
    if (composing.current) return;
    setDraft(value);
  }, [value]);

  // 提交时读取 DOM 里的实时值，而不是依赖 draft 闭包：输入和失焦落在同一批 React 更新里时
  // （快速输入后立刻点走），闭包里的 draft 还是上一次渲染的旧值，会静默丢掉最后一次输入。
  const commit = (nextValue?: string) => {
    if (committed.current || composing.current) return;
    committed.current = true;
    const next = nextValue ?? textarea.current?.value ?? draft;
    if (next === value) onCancel();
    else onCommit(next);
  };

  return (
    <>
    <textarea
      ref={textarea}
      className={`inline-text-editor ${className ?? ""}`.trim()}
      value={draft}
      rows={1}
      aria-label={ariaLabel}
      spellCheck={false}
      onSelect={event => setHasSelection(event.currentTarget.selectionStart !== event.currentTarget.selectionEnd)}
      onMouseUp={event => setHasSelection(event.currentTarget.selectionStart !== event.currentTarget.selectionEnd)}
      onKeyUp={event => setHasSelection(event.currentTarget.selectionStart !== event.currentTarget.selectionEnd)}
      onChange={(event) => setDraft(event.target.value)}
      onCompositionStart={() => {
        composing.current = true;
      }}
      onCompositionEnd={(event) => {
        composing.current = false;
        setDraft(event.currentTarget.value);
      }}
      onPaste={(event) => {
        // 只接受纯文本，避免把富文本样式带进 ContentDoc。
        event.preventDefault();
        const text = event.clipboardData.getData("text/plain");
        const element = event.currentTarget;
        const start = element.selectionStart ?? draft.length;
        const end = element.selectionEnd ?? start;
        const next = `${draft.slice(0, start)}${text}${draft.slice(end)}`;
        setDraft(next);
        requestAnimationFrame(() => {
          const caret = start + text.length;
          element.setSelectionRange(caret, caret);
        });
      }}
      onKeyDown={(event) => {
        if (composing.current) return;
        if (onToggleBold && (event.ctrlKey || event.metaKey) && !event.altKey && event.key.toLowerCase() === "b") {
          event.preventDefault();
          toggleBold();
          return;
        }
        if (event.key === "Escape") {
          event.preventDefault();
          committed.current = true;
          onCancel();
          return;
        }
        // Enter 提交；Shift+Enter 留给多行题干。
        if (event.key === "Enter" && !event.shiftKey) {
          event.preventDefault();
          commit(event.currentTarget.value);
        }
      }}
      onBlur={(event) => commit(event.currentTarget.value)}
    />
    {onToggleBold ? <span className="instruction-inline-format" role="toolbar" aria-label="题目说明格式" onMouseDown={event => event.preventDefault()} onPointerDown={event => event.preventDefault()}>
      <button type="button" disabled={!hasSelection} aria-label={bold ? "取消加粗" : "加粗"} aria-pressed={bold} title="选中文字后加粗 / 取消加粗 (Ctrl+B)" onClick={toggleBold}><strong>B</strong> {bold ? "取消加粗" : "加粗"}</button>
      <small>选中文字后设置格式</small>
    </span> : null}
    </>
  );
}
