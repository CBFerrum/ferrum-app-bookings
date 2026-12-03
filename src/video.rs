//! A video meeting per booking (audit BK-48), through the connector `bookings_comms`. A Video service that states no
//! link of its own gets a meeting of the Mail, Chat and Calendar app (Comms) for each booking once it is confirmed,
//! hosted by the booked staff member. The guest's own join link is written to the booking's `location`, so the guest
//! page, the confirmation, the reminders and the calendar entry all carry it; a booking moved moves its meeting (the
//! link stays the same) and one cancelled or expired ends it.
//!
//! Every step is one of Comms' operations, called through the platform's gate in the booking's own transaction
//! (`uses` of `packages/bookings_comms/package.yaml`): a booking that fails to save leaves no meeting, and the room is
//! closed by Comms' own job after the commit. It runs from `after_save`, once the booking's status is final, so a
//! booking waiting for its deposit gets no meeting. A meeting that cannot be made never stops a booking.

use crate::time;
use chrono::Utc;
use ferrum_domain::util::{id, s, sys};
use ferrum_kernel::capability::Invocation;
use ferrum_kernel::{Doc, Error, HookCtx, Result};
use serde_json::{Value, json};
use uuid::Uuid;

pub(crate) const PACKAGE: &str = "bookings_comms";
pub(crate) const OPEN: &str = "comms.record_meeting.open";
pub(crate) const RESCHEDULE: &str = "comms.record_meeting.reschedule";
pub(crate) const GUEST_LINK: &str = "comms.record_meeting.guest_link";
pub(crate) const END: &str = "comms.record_meeting.end";

/// One of Comms' meeting operations, as Bookings, in the booking's transaction; `key` for those that change something.
async fn call(hc: &mut HookCtx<'_>, capability: &str, input: Value, key: Option<String>) -> Result<Value> {
    let mut inv = Invocation::new(capability, input);
    if let Some(key) = key {
        inv = inv.key(key);
    }
    Ok(hc.kernel.call_tx(&crate::keys::handle(hc.kernel)?, &sys(hc.ctx), hc.tx, &inv).await?.result)
}

/// Brings the booking's meeting in step with the booking just saved (`doc`, its state before `old`): the LAST step of
/// the booking's `after_save`.
pub async fn sync(hc: &mut HookCtx<'_>, doc: &Doc, old: Option<&Doc>) -> Result<()> {
    if s(doc, "location_type") != Some("Video") || !hc.ctx.schema.packages.iter().any(|p| p == PACKAGE) {
        return Ok(());
    }
    let (Some(booking), Some(service)) = (id(doc, "id"), id(doc, "service")) else { return Ok(()) };
    // The service's own link (or number) is what its guests are given.
    let own = crate::calendar::service(hc.tx, hc.ctx.tenant, service).await?.is_some_and(|svc| svc.location.as_deref().is_some_and(|l| !l.trim().is_empty()));
    if own {
        return Ok(());
    }
    let tenant = hc.ctx.tenant;
    match steps(hc, doc, old, booking).await {
        Ok(()) => Ok(()),
        Err(Error::Unavailable(_)) => Ok(()),
        Err(e @ Error::Retryable(_)) => Err(e),
        Err(e) if e.code() == "capability_unavailable" => Ok(()),
        Err(e) => {
            tracing::warn!(%tenant, %booking, "no video meeting for this booking: {e}");
            Ok(())
        }
    }
}

async fn steps(hc: &mut HookCtx<'_>, doc: &Doc, old: Option<&Doc>, booking: Uuid) -> Result<()> {
    let status = s(doc, "status").unwrap_or_default();
    let was = old.and_then(|o| s(o, "status")).unwrap_or_default();
    let meeting = id(doc, "bcm_meeting");
    match status {
        "Confirmed" => {}
        "Cancelled" | "Expired" if meeting.is_some() && was != status => {
            let m = meeting.unwrap_or_default();
            call(hc, END, json!({"id": m}), Some(format!("meeting:{booking}:end:{m}"))).await?;
            return Ok(());
        }
        _ => return Ok(()),
    }
    let (Some(start), Some(end)) = (time(doc, "start_time"), time(doc, "end_time")) else { return Ok(()) };
    if end <= Utc::now() {
        return Ok(());
    }
    let reopened = matches!(was, "Expired" | "Cancelled");
    let version = doc.get("version").and_then(Value::as_i64).unwrap_or(0);
    let moved = old.is_some_and(|o| o.get("start_time") != doc.get("start_time") || o.get("end_time") != doc.get("end_time"));
    let meeting = match meeting {
        Some(m) if !reopened => {
            if moved {
                let times = json!({"id": m, "params": {"starts_at": crate::ts(start), "ends_at": crate::ts(end)}});
                call(hc, RESCHEDULE, times, Some(format!("meeting:{booking}:v{version}"))).await?;
            } else if s(doc, "location").is_some_and(|l| !l.trim().is_empty()) {
                return Ok(());
            }
            m
        }
        _ => {
            let host = host(hc, doc).await?;
            let key = if reopened { format!("meeting:{booking}:r{version}") } else { format!("meeting:{booking}") };
            let input = json!({"params": {"reference_entity": "Booking", "reference_id": booking.to_string(),
                "title": s(doc, "service_name").unwrap_or("Appointment"), "starts_at": crate::ts(start), "ends_at": crate::ts(end), "host": host.to_string()}});
            let made = call(hc, OPEN, input, Some(key)).await?;
            let m: Uuid = made["id"].as_str().and_then(|v| v.parse().ok()).ok_or_else(|| Error::internal("Comms answered no meeting"))?;
            let same = made["starts_at"].as_str().and_then(|t| ferrum_kernel::value::parse_datetime(t).ok()) == Some(start)
                && made["ends_at"].as_str().and_then(|t| ferrum_kernel::value::parse_datetime(t).ok()) == Some(end);
            if made["made"] == json!(false) && !same {
                let times = json!({"id": m, "params": {"starts_at": crate::ts(start), "ends_at": crate::ts(end)}});
                call(hc, RESCHEDULE, times, Some(format!("meeting:{booking}:v{version}"))).await?;
            }
            m
        }
    };
    // A guest without an address still gets a link: it is for this meeting only either way.
    let email = s(doc, "guest_email").map_or_else(|| format!("guest-{}@bookings.invalid", booking.simple()), str::to_string);
    let link = call(hc, GUEST_LINK, json!({"id": meeting, "params": {"name": s(doc, "guest_name").unwrap_or_default(), "email": email}}), None).await?;
    let url = link["url"].as_str().unwrap_or_default().to_string();
    if id(doc, "bcm_meeting") != Some(meeting) || s(doc, "location") != Some(url.as_str()) {
        let patch = crate::obj(json!({"bcm_meeting": meeting.to_string(), "location": url}));
        hc.kernel.set_values_tx(&sys(hc.ctx), hc.tx, "Booking", booking, patch).await?;
    }
    Ok(())
}

/// The booked staff member's user, else whoever is making the change.
async fn host(hc: &mut HookCtx<'_>, doc: &Doc) -> Result<Uuid> {
    let by_email: Option<Uuid> = match s(doc, "staff_email") {
        Some(email) => {
            sqlx::query_scalar("select id from app_user where tenant_id = $1 and is_active and lower(email::text) = lower($2)")
                .bind(hc.ctx.tenant)
                .bind(email)
                .fetch_optional(&mut **hc.tx)
                .await?
        }
        None => None,
    };
    Ok(by_email.unwrap_or(hc.ctx.user))
}
