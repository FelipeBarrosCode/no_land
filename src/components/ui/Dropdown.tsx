import clsx from "clsx";
import { Children, isValidElement, useEffect, useId, useLayoutEffect, useRef, useState, type KeyboardEvent, type ReactNode } from "react";
import { createPortal } from "react-dom";

interface OptionProps {
  value?: string | number;
  disabled?: boolean;
  children: ReactNode;
}

// Declarative options are read by Dropdown, never rendered as native controls.
export function DropdownOption(_props: OptionProps) {
  return null;
}

interface DropdownProps {
  value: string | number;
  onValueChange: (value: string) => void;
  disabled?: boolean;
  className?: string;
  children: ReactNode;
  "aria-label"?: string;
}

export function Dropdown({ value, onValueChange, disabled, className, children, "aria-label": label }: DropdownProps) {
  const listId = useId();
  const trigger = useRef<HTMLButtonElement>(null);
  const list = useRef<HTMLDivElement>(null);
  const [active, setActive] = useState<number | null>(null);
  const [position, setPosition] = useState<{ left: number; width: number; top?: number; bottom?: number; maxHeight: number }>();
  const search = useRef({ text: "", at: 0 });
  const options = Children.toArray(children).flatMap((child) => {
    if (!isValidElement<OptionProps>(child) || child.type !== DropdownOption) return [];
    const text = Children.toArray(child.props.children).join("").trim();
    return [{ ...child.props, value: String(child.props.value ?? text), text }];
  });
  const selected = options.findIndex((option) => option.value === String(value));
  const enabled = options.flatMap((option, index) => option.disabled ? [] : [index]);
  const open = active !== null && !disabled && enabled.length > 0;
  const current = active !== null && enabled.includes(active) ? active : enabled[0];
  const optionId = (index: number) => `${listId}-${index}`;

  useLayoutEffect(() => {
    if (!open) return;
    function place() {
      const rect = trigger.current?.getBoundingClientRect();
      if (!rect) return;
      const below = window.innerHeight - rect.bottom - 8;
      const above = rect.top - 8;
      const upward = below < 180 && above > below;
      setPosition({ left: rect.left, width: rect.width, maxHeight: Math.min(280, Math.max(0, upward ? above : below)),
        ...(upward ? { bottom: window.innerHeight - rect.top + 4 } : { top: rect.bottom + 4 }) });
    }
    place();
    const onScroll = (event: Event) => { if (event.target !== list.current) place(); };
    window.addEventListener("resize", place);
    window.addEventListener("scroll", onScroll, true);
    return () => {
      window.removeEventListener("resize", place);
      window.removeEventListener("scroll", onScroll, true);
    };
  }, [open]);

  useLayoutEffect(() => {
    const popup = list.current;
    const item = current === undefined ? undefined : popup?.children[current];
    if (!open || !popup || !item) return;
    const bounds = popup.getBoundingClientRect();
    const row = item.getBoundingClientRect();
    if (row.top < bounds.top) popup.scrollTop += row.top - bounds.top;
    else if (row.bottom > bounds.bottom) popup.scrollTop += row.bottom - bounds.bottom;
  }, [open, current, position]);

  useEffect(() => {
    if (!open) return;
    function closeOutside(event: PointerEvent) {
      if (event.target instanceof Node && !trigger.current?.contains(event.target) && !list.current?.contains(event.target)) {
        setActive(null);
      }
    }
    document.addEventListener("pointerdown", closeOutside, true);
    return () => document.removeEventListener("pointerdown", closeOutside, true);
  }, [open]);

  useEffect(() => {
    if (disabled) setActive(null);
  }, [disabled]);

  function start(last = false) {
    search.current.text = "";
    setActive(enabled.includes(selected) ? selected : (last ? enabled[enabled.length - 1] : enabled[0]) ?? null);
  }

  function choose(index: number) {
    const option = options[index];
    if (!option || option.disabled) return;
    setActive(null);
    if (option.value !== String(value)) onValueChange(option.value);
  }

  function onKeyDown(event: KeyboardEvent<HTMLButtonElement>) {
    if (event.key === "Escape" && open) {
      event.preventDefault();
      event.stopPropagation();
      setActive(null);
    } else if (["ArrowDown", "ArrowUp", "Home", "End"].includes(event.key)) {
      event.preventDefault();
      const offset = event.key === "ArrowUp" ? -1 : 1;
      if (event.key === "Home") setActive(enabled[0] ?? null);
      else if (event.key === "End") setActive(enabled[enabled.length - 1] ?? null);
      else if (!open) start(offset < 0);
      else setActive(enabled[Math.max(0, Math.min(enabled.length - 1, enabled.indexOf(current) + offset))]);
    } else if (event.key === "Enter" || event.key === " ") {
      event.preventDefault();
      if (open) choose(current);
      else start();
    } else if (event.key.length === 1 && !event.ctrlKey && !event.metaKey && !event.altKey) {
      const now = Date.now();
      const previous = now - search.current.at < 700 ? search.current.text : "";
      const letter = event.key.toLocaleLowerCase();
      const text = previous + letter;
      search.current = { text, at: now };
      const prefix = [...text].every((character) => character === letter) ? letter : text;
      const next = enabled.findIndex((index) => index === (open ? current : selected));
      const ordered = prefix.length === 1 ? [...enabled.slice(next + 1), ...enabled.slice(0, next + 1)] : enabled;
      const match = ordered.find((index) => options[index].text.toLocaleLowerCase().startsWith(prefix));
      if (match !== undefined) { event.preventDefault(); setActive(match); }
    }
  }

  return (
    <span className={clsx("block min-w-0", className)}>
      <button ref={trigger} type="button" role="combobox" aria-label={label}
        aria-expanded={open} aria-controls={open ? listId : undefined}
        aria-activedescendant={open && current !== undefined ? optionId(current) : undefined}
        disabled={disabled || enabled.length === 0} onKeyDown={onKeyDown} onBlur={() => setActive(null)}
        onClick={() => {
          trigger.current?.focus();
          if (open) setActive(null);
          else start();
        }}
        className="flex min-h-9 w-full items-center justify-between gap-3 border border-[#3f476c] bg-[#0b0f23] px-3 py-2 text-left text-[#dff8ff] shadow-[inset_0_0_0_2px_#121731] outline-none focus-visible:border-neon-cyan disabled:cursor-not-allowed disabled:opacity-50">
        <span className="truncate">{(options[selected] ?? options[0])?.children}</span>
        <svg className="size-4 shrink-0" viewBox="0 0 16 16" fill="none" aria-hidden="true">
          <path d="m4 6 4 4 4-4" stroke="currentColor" strokeWidth="1.5" />
        </svg>
      </button>
      {open && position && createPortal(
        <div ref={list} id={listId} role="listbox" aria-label={label} style={position}
          onMouseDown={(event) => event.preventDefault()}
          className="fixed z-[150] overflow-y-auto overscroll-contain border border-[#495188] bg-[#0b0f23] p-1 text-[#dff8ff] shadow-xl">
          {options.map((option, index) => (
            <div key={option.value} id={optionId(index)} role="option" aria-selected={selected === index} aria-disabled={option.disabled || undefined}
              onClick={(event) => { event.preventDefault(); event.stopPropagation(); choose(index); }}
              className={clsx("break-words px-2 py-1.5", option.disabled ? "opacity-50" : "cursor-pointer hover:bg-[#252d53]",
                index === current && "bg-[#252d53]", selected === index && "font-semibold text-neon-cyan")}>
              {option.children}
            </div>
          ))}
        </div>, document.body,
      )}
    </span>
  );
}
