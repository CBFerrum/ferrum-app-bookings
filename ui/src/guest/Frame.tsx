// The public booking page's chrome: no bar and no sign-in (the platform serves it as a public page),
// the workspace's brand around the page (the kit's PublicFrame), and the few things every guest page shares.

import { type ReactNode, useCallback, useEffect, useState } from "react";
import { Link } from "react-router";
import { ApiError, t, isolate, type PublicBrand } from "@ferrum/client";
import { CalendarDays } from "lucide-react";
import { PublicFrame, StatePanel } from "@ferrum/kit";
import { Failed } from "../states";
import { browserZone, isZone, prefers12Hour } from "../zone";

/** `brand`: the one Booking Settings name (its stylesheet is linked after the page's own); none: the one the address gives. */
export function Frame({ children, wide, brand }: { children: ReactNode; wide?: boolean; brand?: PublicBrand | null }) {
  const css = brand?.css;
  useEffect(() => {
    if (!css) return;
    const link = document.createElement("link");
    link.rel = "stylesheet";
    link.href = css;
    document.head.appendChild(link);
    return () => link.remove();
  }, [css]);
  return (
    <PublicFrame brand={brand ?? undefined}>
      <div className={wide ? "gb-page gb-main gb-main-wide" : "gb-page gb-main"}>{children}</div>
    </PublicFrame>
  );
}

export function Loading({ label }: { label: string }) {
  return <StatePanel kind="loading" title={isolate(label)} />;
}

/** A page that does not work: the address is wrong, the page is closed, or the link has run out
 *  (`home` is the booking page, where a guest can start again). */
export function Closed({ error, what, home, onRetry }: { error: unknown; what: "page" | "link"; home?: string; onRetry?: () => void }) {
  if (error instanceof ApiError && error.status === 404) {
    return what === "page" ? (
      <StatePanel kind="empty" title={t("This booking page is not open")} icon={CalendarDays}>
        {t("It may be switched off for now, or the address is not quite right. Please get in touch with the business directly.")}
      </StatePanel>
    ) : (
      <StatePanel
        kind="empty"
        title={t("This link does not work")}
        icon={CalendarDays}
        action={
          home && (
            <Link to={home} className="btn btn-primary btn-md">
              {t("Book an appointment")}
            </Link>
          )
        }
      >
        {t("Booking links stop working a month after the appointment, and only open the booking they were made for. Check the link in your confirmation email, or get in touch with the business.")}
      </StatePanel>
    );
  }
  return <Failed error={error} onRetry={onRetry} title={t("We could not load this page")} />;
}

/** A setting the guest chose, kept in this browser (and quietly forgotten where storage is off). */
function remembered(key: string): string | null {
  try {
    return localStorage.getItem(`ferrum.bookings.${key}`);
  } catch {
    return null;
  }
}

function remember(key: string, value: string) {
  try {
    localStorage.setItem(`ferrum.bookings.${key}`, value);
  } catch {
    /* not kept */
  }
}

/** The zone times are shown in (the browser's until the guest says otherwise) and the 12 or 24 hour clock. */
export function useDisplay() {
  const [zone, setZoneState] = useState(() => {
    const kept = remembered("zone");
    return kept && isZone(kept) ? kept : browserZone();
  });
  const [hour12, setHour12State] = useState(() => {
    const kept = remembered("hour12");
    return kept === null ? prefers12Hour() : kept === "1";
  });
  const setZone = useCallback((z: string) => {
    if (!isZone(z)) return;
    setZoneState(z);
    remember("zone", z);
  }, []);
  const setHour12 = useCallback((h: boolean) => {
    setHour12State(h);
    remember("hour12", h ? "1" : "0");
  }, []);
  // Whether the guest chose the zone (now or before): a location's own zone does not replace their choice.
  const [chosen, setChosen] = useState(() => !!remembered("zone"));
  const choose = useCallback(
    (z: string) => {
      setZone(z);
      setChosen(true);
    },
    [setZone],
  );
  return { zone, setZone: choose, hour12, setHour12, chosen };
}

export function ClockSwitch({ hour12, onChange }: { hour12: boolean; onChange: (h: boolean) => void }) {
  return (
    <div className="segmented gb-clock" role="group" aria-label={t("Clock")}>
      <button type="button" aria-pressed={hour12} onClick={() => onChange(true)}>
        12h
      </button>
      <button type="button" aria-pressed={!hour12} onClick={() => onChange(false)}>
        24h
      </button>
    </div>
  );
}
