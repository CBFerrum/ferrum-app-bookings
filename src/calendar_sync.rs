//! Staff members' calendars in the Mail, Chat and Calendar app (Comms), through the connector `bookings_comms`.
//! What makes a staff member busy there (their own calendar, a subscription, one kept in step with Google or Microsoft)
//! is read through Comms' operations every quarter of an hour and at once when Comms says it changed, and kept in
//! `bookings_outside_busy`, which availability reads under the booking's locks; a coming booking it now overlaps is
//! marked (FEO-032). A confirmed booking is written into its staff member's calendar as a locked event, moved with
//! it and cancelled with it. Bookings' own events never count as busy for a booking (`except_entity`).

use crate::Instant;
use crate::engine::{Span, merge};
use async_trait::async_trait;
use chrono::{Duration, Utc};
use ferrum_domain::util::{id, s, sys};
use ferrum_kernel::capability::Invocation;
use ferrum_kernel::outbox::{self, Event};
use ferrum_kernel::{Ctx, Doc, Error, EventSink, HookCtx, Kernel, Result, Tx};
use ferrum_meta::Schema;
use serde_json::{Value, json};
use std::sync::Arc;
use uuid::Uuid;

const EVERY: Duration = Duration::minutes(15);
/// The longest span one busy read may cover.
const PIECE: Duration = Duration::days(62);

async fn call(k: &Kernel, ctx: &Ctx, tx: &mut Tx, capability: &str, input: Value, key: Option<String>) -> Result<Value> {
    let mut inv = Invocation::new(capability, input);
    if let Some(key) = key {
        inv = inv.key(key);
    }
    Ok(k.call_tx(&crate::keys::handle(k)?, ctx, tx, &inv).await?.result)
}

fn installed(schema: &Schema) -> bool {
    schema.packages.iter().any(|p| p == crate::video::PACKAGE)
}

/// The window busy times are read over: from yesterday to as far ahead as any service may be booked, and a day.
async fn window(k: &Kernel, tenant: Uuid, now: Instant) -> Result<(Instant, Instant)> {
    let mut tx = k.db.tenant_tx(tenant).await?;
    let settings = crate::settings::load(&mut tx, tenant).await?;
    let ahead: Option<i64> =
        sqlx::query_scalar("select max(max_advance_days) from e_booking_service where tenant_id = $1").bind(tenant).fetch_one(&mut *tx).await?;
    tx.commit().await?;
    let ahead = settings.max_advance.max(Duration::days(ahead.unwrap_or(0)));
    Ok((now - Duration::days(1), now + ahead + Duration::days(1)))
}

/// Reads the busy times of every staff member due (not read for a quarter of an hour).
pub(crate) async fn read_due(k: &Kernel, tenant: Uuid, schema: Arc<Schema>, now: Instant) -> Result<usize> {
    let mut tx = k.db.tenant_tx(tenant).await?;
    if !installed(&schema) {
        sqlx::query("delete from bookings_outside_busy where tenant_id = $1").bind(tenant).execute(&mut *tx).await?;
        tx.commit().await?;
        return Ok(0);
    }
    let due: Vec<(Uuid, String)> = sqlx::query_as(
        "select id, lower(email::text) from e_booking_staff where tenant_id = $1 and coalesce(active, false) and email is not null \
         and (outside_calendar_tried is null or outside_calendar_tried <= $2) order by id",
    )
    .bind(tenant)
    .bind(now - EVERY)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    let (from, to) = window(k, tenant, now).await?;
    let ctx = Ctx::system(tenant, schema);
    let mut read = 0;
    for (staff, email) in due {
        match read_one(k, &ctx, staff, &email, from, to, now).await {
            Ok(true) => read += 1,
            Ok(false) => {}
            Err(e) => tracing::warn!(%tenant, %staff, "busy times not read: {e}"),
        }
    }
    Ok(read)
}

/// One staff member's busy times, from their calendars in Comms, in one transaction. A refusal keeps what was read
/// before and says why on the staff record.
async fn read_one(k: &Kernel, ctx: &Ctx, staff: Uuid, email: &str, from: Instant, to: Instant, now: Instant) -> Result<bool> {
    let tenant = ctx.tenant;
    let mut tx = k.db.tenant_tx(tenant).await?;
    let mut v = Doc::new();
    v.insert("outside_calendar_tried".into(), json!(crate::ts(now)));
    let found = spans(k, ctx, &mut tx, email, from, to).await;
    let read = match found {
        Ok(spans) => {
            sqlx::query("delete from bookings_outside_busy where tenant_id = $1 and staff = $2").bind(tenant).bind(staff).execute(&mut *tx).await?;
            let (starts, ends): (Vec<Instant>, Vec<Instant>) = spans.iter().map(|s| (s.start, s.end)).unzip();
            sqlx::query(
                "insert into bookings_outside_busy (tenant_id, staff, from_time, to_time) select $1, $2, f, t from unnest($3::timestamptz[], $4::timestamptz[]) as x(f, t)",
            )
            .bind(tenant)
            .bind(staff)
            .bind(&starts)
            .bind(&ends)
            .execute(&mut *tx)
            .await?;
            clashes(k, ctx, &mut tx, staff, now).await?;
            v.insert("outside_calendar_read".into(), json!(crate::ts(now)));
            v.insert("outside_calendar_error".into(), Value::Null);
            true
        }
        Err(e @ (Error::Retryable(_) | Error::Db(_))) => return Err(e),
        Err(e) => {
            v.insert("outside_calendar_error".into(), json!(e.to_string().chars().take(140).collect::<String>()));
            false
        }
    };
    k.set_values_tx(ctx, &mut tx, "BookingStaff", staff, v).await?;
    tx.commit().await?;
    Ok(read)
}

/// The owner's busy times over `from`..`to`, merged; none when they keep no calendar in Comms.
async fn spans(k: &Kernel, ctx: &Ctx, tx: &mut Tx, email: &str, from: Instant, to: Instant) -> Result<Vec<Span>> {
    let listed = call(k, ctx, tx, "comms.calendar.list", json!({"filters": [["owner", "=", email]], "limit": 1}), None).await?;
    let rows = listed.get("rows").or(listed.get("data")).cloned().unwrap_or(listed.clone());
    let Some(calendar) = rows.as_array().and_then(|r| r.first()).and_then(|c| c["id"].as_str()).map(str::to_string) else { return Ok(vec![]) };
    let mut out = Vec::new();
    let mut a = from;
    while a < to {
        let b = (a + PIECE).min(to);
        // Bookings' own events are the bookings themselves: never a clash with themselves.
        let input = json!({"id": calendar, "params": {"from": crate::ts(a), "to": crate::ts(b), "except_entity": "Booking"}});
        let busy = call(k, ctx, tx, "comms.calendar.busy", input, None).await?;
        for span in busy["busy"].as_array().into_iter().flatten() {
            let at = |f: &str| span[f].as_str().and_then(|t| ferrum_kernel::value::parse_datetime(t).ok());
            if let (Some(start), Some(end)) = (at("start"), at("end"))
                && end > start
            {
                out.push(Span { start, end });
            }
        }
        a = b;
    }
    Ok(merge(out))
}

/// Marks the staff member's coming bookings that their outside calendar is now busy over, and
/// clears those it no longer is (FEO-032). A booking kept despite a clash is not marked again at its
/// time; moved, it is checked again. The staff member is told of each one newly marked, and the
/// guest's page says it may need another time.
async fn clashes(k: &Kernel, ctx: &Ctx, tx: &mut ferrum_kernel::Tx, staff: Uuid, now: Instant) -> Result<()> {
    let coming: Vec<(Uuid, bool, Option<Instant>, Option<Instant>, bool)> = sqlx::query_as(
        "select b.id, coalesce(b.outside_clash, false), b.outside_clash_kept, b.scheduled_at, exists (select 1 from bookings_outside_busy o \
         where o.tenant_id = b.tenant_id and o.staff = b.staff and o.from_time < b.end_time and o.to_time > b.start_time) \
         from e_booking b where b.tenant_id = $1 and b.staff = $2 and b.status in ('Pending', 'Confirmed') and b.start_time > $3",
    )
    .bind(ctx.tenant)
    .bind(staff)
    .bind(now)
    .fetch_all(&mut **tx)
    .await?;
    for (booking, marked, kept, scheduled, busy) in coming {
        let kept_here = kept.is_some_and(|k| scheduled.is_none_or(|s| k >= s));
        let v = match (busy, marked) {
            (true, false) if !kept_here => json!({"outside_clash": true, "outside_clash_since": crate::ts(now)}),
            (false, true) => json!({"outside_clash": false, "outside_clash_since": null}),
            _ => continue,
        };
        k.set_values_tx(ctx, tx, "Booking", booking, v.as_object().cloned().unwrap_or_default()).await?;
        if busy {
            let b = k.get_tx(ctx, tx, "Booking", booking, false).await?;
            crate::notify::tell_staff(k, ctx, tx, &b, crate::notify::StaffNote::Clash).await?;
        }
    }
    Ok(())
}

/// Comms says a person's busy times changed: their staff record is read again at once, once per event.
pub struct BusyChanged;

#[async_trait]
impl EventSink for BusyChanged {
    async fn on_event(&self, k: &Kernel, ev: &Event) -> Result<()> {
        if ev.topic != "comms.calendar_busy_changed" {
            return Ok(());
        }
        let schema = k.registry.schema(ev.tenant_id).await?;
        if !installed(&schema) {
            return Ok(());
        }
        let owner = ev.payload.get("owner").and_then(Value::as_str).unwrap_or_default().trim().to_lowercase();
        let mut tx = k.db.tenant_tx(ev.tenant_id).await?;
        if !outbox::first_time(&mut tx, ev.tenant_id, "bookings.busy", ev.id).await? {
            tx.commit().await?;
            return Ok(());
        }
        let staff: Vec<Uuid> =
            sqlx::query_scalar("select id from e_booking_staff where tenant_id = $1 and coalesce(active, false) and lower(email::text) = $2")
                .bind(ev.tenant_id)
                .bind(&owner)
                .fetch_all(&mut *tx)
                .await?;
        tx.commit().await?;
        let now = Utc::now();
        let (from, to) = window(k, ev.tenant_id, now).await?;
        let ctx = Ctx::system(ev.tenant_id, schema);
        for s in staff {
            read_one(k, &ctx, s, &owner, from, to, now).await?;
        }
        Ok(())
    }
}

/// Keeps the booking's event in its staff member's calendar in step with the booking just saved: written when it is
/// confirmed, moved with it, cancelled with it. Called from the booking's `after_save`, after its meeting.
pub(crate) async fn event(hc: &mut HookCtx<'_>, doc: &Doc, old: Option<&Doc>) -> Result<()> {
    if !installed(&hc.ctx.schema) || s(doc, "staff_email").is_none() {
        return Ok(());
    }
    let Some(booking) = id(doc, "id") else { return Ok(()) };
    let tenant = hc.ctx.tenant;
    match steps(hc, doc, old, booking).await {
        Ok(()) => Ok(()),
        Err(e @ Error::Retryable(_)) => Err(e),
        Err(e) if e.code() == "capability_unavailable" => Ok(()),
        Err(e) => {
            tracing::warn!(%tenant, %booking, "the booking is not in its staff member's calendar: {e}");
            Ok(())
        }
    }
}

async fn steps(hc: &mut HookCtx<'_>, doc: &Doc, old: Option<&Doc>, booking: Uuid) -> Result<()> {
    let sctx = sys(hc.ctx);
    // As stored: the meeting may have just written its link.
    let b = hc.kernel.get_tx(&sctx, hc.tx, "Booking", booking, false).await?;
    let status = s(&b, "status").unwrap_or_default();
    let version = doc.get("version").and_then(Value::as_i64).unwrap_or(0);
    let event = id(&b, "bcm_event");
    let subject = format!("{}: {}", s(&b, "service_name").unwrap_or("Booking"), s(&b, "guest_name").unwrap_or_default());
    match (status, event) {
        ("Confirmed", None) => {
            let values = json!({"subject": subject, "starts_at": b.get("start_time"), "ends_at": b.get("end_time"), "location": b.get("location"),
                "owner": b.get("staff_email"), "locked": true, "reference_entity": "Booking", "reference_id": booking.to_string()});
            let made =
                call(hc.kernel, &sctx, hc.tx, "comms.calendar_event.create", json!({"values": values}), Some(format!("booking:{booking}:event"))).await?;
            if let Some(e) = made["id"].as_str() {
                hc.kernel.set_values_tx(&sctx, hc.tx, "Booking", booking, crate::obj(json!({"bcm_event": e}))).await?;
            }
        }
        ("Confirmed", Some(e)) => {
            let changed = old.is_none_or(|o| ["status", "start_time", "end_time", "staff_email", "location"].iter().any(|f| o.get(*f) != b.get(*f)));
            if changed {
                let values = json!({"status": "Confirmed", "starts_at": b.get("start_time"), "ends_at": b.get("end_time"), "location": b.get("location"),
                    "owner": b.get("staff_email"), "subject": subject});
                call(
                    hc.kernel,
                    &sctx,
                    hc.tx,
                    "comms.calendar_event.update",
                    json!({"id": e, "values": values}),
                    Some(format!("booking:{booking}:event:v{version}")),
                )
                .await?;
            }
        }
        ("Cancelled" | "Expired", Some(e)) if old.and_then(|o| s(o, "status")) != Some(status) => {
            call(
                hc.kernel,
                &sctx,
                hc.tx,
                "comms.calendar_event.update",
                json!({"id": e, "values": {"status": "Cancelled"}}),
                Some(format!("booking:{booking}:event:v{version}")),
            )
            .await?;
        }
        _ => {}
    }
    Ok(())
}
