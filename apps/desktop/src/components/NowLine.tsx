import { useEffect, useId, useLayoutEffect, useRef, useState, type ReactElement } from "react";

import { ASSERTIVENESS_GROUPS, type AppSnapshot, type Assertiveness } from "../types.js";
import { effectiveAssertiveness, nowLine } from "../view-model.js";
import { InfoIcon } from "./LineIcons.js";
import { useI18n } from "../i18n/index.js";
import { renderUiText, type StatusView } from "../app-view.js";

function positionModeMenu(trigger: HTMLButtonElement, menu: HTMLDivElement): void {
  const edge = 8;
  const gap = 4;
  const { clientWidth: viewportWidth, clientHeight: viewportHeight } = document.documentElement;
  menu.style.maxWidth = `${Math.max(0, viewportWidth - 2 * edge)}px`;
  menu.style.maxHeight = `${Math.max(0, viewportHeight - 2 * edge)}px`;

  const anchor = trigger.getBoundingClientRect();
  const { width, height } = menu.getBoundingClientRect();
  const below = anchor.bottom + gap;
  const above = anchor.top - gap - height;
  const fitsBelow = below + height <= viewportHeight - edge;
  const top = !fitsBelow && above >= edge ? above : below;

  menu.style.left = `${Math.max(edge, Math.min(anchor.right - width, viewportWidth - edge - width))}px`;
  menu.style.top = `${Math.max(edge, Math.min(top, viewportHeight - edge - height))}px`;
}

export function NowLine({ snapshot, observerError, onOpenDetails, onAssertiveness }: { readonly snapshot: AppSnapshot; readonly observerError: StatusView["observerError"]; readonly onOpenDetails: () => void; readonly onAssertiveness: (value: Assertiveness) => void }): ReactElement {
  const [now, setNow] = useState(Date.now());
  const [menuOpen, setMenuOpen] = useState(false);
  const modePickerRef = useRef<HTMLDivElement>(null);
  const modeButtonRef = useRef<HTMLButtonElement>(null);
  const menuRef = useRef<HTMLDivElement>(null);
  const menuId = useId();
  useEffect(() => {
    const timer = window.setInterval(() => setNow(Date.now()), 30_000);
    return () => window.clearInterval(timer);
  }, []);
  useLayoutEffect(() => {
    if (!menuOpen) return;
    const trigger = modeButtonRef.current;
    const menu = menuRef.current;
    if (trigger === null || menu === null) return;
    const reposition = (): void => positionModeMenu(trigger, menu);
    reposition();
    const first = menu.querySelector<HTMLButtonElement>('[role="menuitemradio"]');
    const checked = menu.querySelector<HTMLButtonElement>('[aria-checked="true"]');
    (checked ?? first)?.focus();
    const closeOnPointerDown = (event: PointerEvent): void => {
      if (event.target instanceof Node && !modePickerRef.current?.contains(event.target)) {
        setMenuOpen(false);
      }
    };
    const closeOnEscape = (event: KeyboardEvent): void => {
      if (event.key === "Escape") {
        event.preventDefault();
        event.stopPropagation();
        setMenuOpen(false);
        modeButtonRef.current?.focus();
      }
    };
    window.addEventListener("resize", reposition);
    window.addEventListener("scroll", reposition, true);
    document.addEventListener("pointerdown", closeOnPointerDown, true);
    document.addEventListener("keydown", closeOnEscape, true);
    return () => {
      window.removeEventListener("resize", reposition);
      window.removeEventListener("scroll", reposition, true);
      document.removeEventListener("pointerdown", closeOnPointerDown, true);
      document.removeEventListener("keydown", closeOnEscape, true);
    };
  }, [menuOpen]);
  const selectedAssertiveness = effectiveAssertiveness(snapshot, now);
  const selectedMode = ASSERTIVENESS_GROUPS.modes.find((value) => value === selectedAssertiveness);
  const { locale, t } = useI18n();
  const detailsLabel = t("details.title");
  const projectedObserverError = observerError === null ? null : {
    message: renderUiText(observerError.message, t),
    occurrence: observerError.occurrence,
  };
  return <section className="now-section">
    <div className="assertiveness-chips" role="group" aria-label={t("now.distance")}>
      <span className="assertiveness-temporary-note">{t("now.temporary")}</span>
      {ASSERTIVENESS_GROUPS.basic.map((value) => <button key={value} type="button" aria-pressed={selectedAssertiveness === value} onClick={() => onAssertiveness(value)}>{t(`now.${value}`)}</button>)}
      <div className="assertiveness-mode-picker" ref={modePickerRef} onBlur={(event) => {
        // WebKitでは項目のクリック前にrelatedTargetがnullのblurが発生する。外側クリックはpointerdownで閉じる。
        if (event.relatedTarget !== null && !event.currentTarget.contains(event.relatedTarget)) setMenuOpen(false);
      }}>
        <button ref={modeButtonRef} type="button" aria-haspopup="menu" aria-expanded={menuOpen} aria-controls={menuId} aria-pressed={selectedMode !== undefined} onClick={() => setMenuOpen((open) => !open)}>
          {selectedMode === undefined ? t("now.otherModes") : t(`now.${selectedMode}`)} <span aria-hidden="true">▽</span>
        </button>
        {menuOpen ? <div id={menuId} className="assertiveness-mode-menu" role="menu" aria-label={t("now.otherModes")} ref={menuRef} onKeyDown={(event) => {
          if (!["ArrowDown", "ArrowUp", "Home", "End"].includes(event.key)) return;
          event.preventDefault();
          const items = [...event.currentTarget.querySelectorAll<HTMLButtonElement>('[role="menuitemradio"]')];
          const index = items.findIndex((item) => item === document.activeElement);
          const next = event.key === "Home" ? 0 : event.key === "End" ? items.length - 1 : (index + (event.key === "ArrowDown" ? 1 : -1) + items.length) % items.length;
          items[next]?.focus();
        }}>
          {ASSERTIVENESS_GROUPS.modes.map((value) => <button key={value} type="button" role="menuitemradio" aria-checked={selectedAssertiveness === value} onClick={() => {
            onAssertiveness(value);
            setMenuOpen(false);
            modeButtonRef.current?.focus();
          }}>{t(`now.${value}`)}</button>)}
        </div> : null}
      </div>
    </div>
    <div className="now-line">
      <span>{nowLine(snapshot, now, locale, projectedObserverError)}</span>
      <button className="icon-button now-details-button" type="button" aria-label={detailsLabel} title={detailsLabel} onClick={onOpenDetails}><InfoIcon /></button>
    </div>
  </section>;
}
