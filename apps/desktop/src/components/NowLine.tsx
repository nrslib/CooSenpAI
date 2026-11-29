import { useEffect, useState, type ReactElement } from "react";

import { ASSERTIVENESS_LEVELS, type AppSnapshot, type Assertiveness } from "../types.js";
import { effectiveAssertiveness, nowLine } from "../view-model.js";
import { InfoIcon } from "./LineIcons.js";
import { useI18n } from "../i18n/index.js";
import { renderUiText, type StatusView } from "../app-view.js";

export function NowLine({ snapshot, observerError, onOpenDetails, onAssertiveness }: { readonly snapshot: AppSnapshot; readonly observerError: StatusView["observerError"]; readonly onOpenDetails: () => void; readonly onAssertiveness: (value: Assertiveness) => void }): ReactElement {
  const [now, setNow] = useState(Date.now());
  useEffect(() => {
    const timer = window.setInterval(() => setNow(Date.now()), 30_000);
    return () => window.clearInterval(timer);
  }, []);
  const selectedAssertiveness = effectiveAssertiveness(snapshot, now);
  const { locale, t } = useI18n();
  const detailsLabel = t("details.title");
  const projectedObserverError = observerError === null ? null : {
    message: renderUiText(observerError.message, t),
    occurrence: observerError.occurrence,
  };
  return <section className="now-section">
    <div className="assertiveness-chips" role="group" aria-label={t("now.distance")}>
      <span className="assertiveness-temporary-note">{t("now.temporary")}</span>
      {ASSERTIVENESS_LEVELS.map((value) => <button key={value} type="button" aria-pressed={selectedAssertiveness === value} onClick={() => onAssertiveness(value)}>{t(`now.${value}`)}</button>)}
    </div>
    <div className="now-line">
      <span>{nowLine(snapshot, now, locale, projectedObserverError)}</span>
      <button className="icon-button now-details-button" type="button" aria-label={detailsLabel} title={detailsLabel} onClick={onOpenDetails}><InfoIcon /></button>
    </div>
  </section>;
}
