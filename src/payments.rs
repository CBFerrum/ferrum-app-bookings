//! Deposits for paid bookings (the `bookings_payments` package, with Payments). A guest's booking of
//! a service that takes a deposit waits as Pending: it is invoiced at once, and part of the invoice
//! is asked for as a payment of the payment account Booking Settings name; the payment taken confirms
//! the booking. Cancelling the booking settles the deposit by the service's terms: cancelled early
//! enough, all of it comes back; later, the service keeps its share. The invoice is credited for what
//! is not kept, and what the guest paid beyond that is asked back as a refund of the payment.
//!
//! Payments' operations are called through the platform's gate in the booking's transaction as
//! Bookings (the `uses` of `packages/bookings_payments/package.yaml`): each once per key, the key the
//! booking and the step. Payments' events are hints: each is claimed once, then the payment is read
//! and the booking moved by what it says now; upkeep reads the payments it waits for, so a lost
//! event is repaired. An unpaid booking's invoice is cancelled only once its payment has ended.

use crate::{doc_id, time};
use async_trait::async_trait;
use chrono::{Duration, Utc};
use ferrum_domain::util::{d, elevated, id, money, s, set, sys};
use ferrum_kernel::capability::Invocation;
use ferrum_kernel::outbox::{self, Event};
use ferrum_kernel::{Ctx, Doc, DocHook, Error, EventSink, HookCtx, Kernel, Result, Tx};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use uuid::Uuid;

pub(crate) const PACKAGE: &str = "bookings_payments";

/// Payments' operations Booking Deposits uses: each declared in its package with the versions it was built for.
pub(crate) const CREATE: &str = "payments.payment_intent.create";
pub(crate) const VOID: &str = "payments.payment_intent.void";
pub(crate) const REFUND: &str = "payments.payment_intent.refund";
/// Payments' records are read through its operations, never its tables, and its rows are never locked from here: the
/// booking's own row lock serialises Bookings' follow, settle and upkeep.
pub(crate) const READ_INTENT: &str = "payments.payment_intent.read";
pub(crate) const READ_ACCOUNT: &str = "payments.payment_account.read";
pub(crate) const READ_REFUND: &str = "payments.payment_refund.read";
/// A refund whose money has left: only then is the guest told "Refunded".
const GONE: [&str; 2] = ["Sent", "Succeeded"];

/// Who claims Payments' events here (`outbox::first_time`).
const CONSUMER: &str = "bookings.deposits";
/// A payment still open to the payer, or being taken.
pub(crate) const LIVE: [&str; 4] = ["Open", "Awaiting Payer", "Processing", "Authorized"];
/// A payment that took nothing and never will.
const ENDED: [&str; 3] = ["Voided", "Expired", "Failed"];

/// Payments' operation `capability` on `input`, as Bookings, for `ctx`'s person, in `tx`, once per `key`: its result.
async fn call(k: &Kernel, ctx: &Ctx, tx: &mut Tx, capability: &str, input: Value, key: String) -> Result<Value> {
    Ok(k.call_tx(&crate::keys::handle(k)?, ctx, tx, &Invocation::new(capability, input).key(key)).await?.result)
}

/// A record of Payments' (`capability` is its read operation), as Bookings, in `tx`: no lock on its row.
pub(crate) async fn read(k: &Kernel, ctx: &Ctx, tx: &mut Tx, capability: &str, id: Uuid) -> Result<Doc> {
    let r = k.call_tx(&crate::keys::handle(k)?, &sys(ctx), tx, &Invocation::new(capability, json!({"id": id}))).await?.result;
    r.as_object().cloned().ok_or_else(|| Error::internal(format!("Payments answered {capability} without the record")))
}

/// The id a result names under `field`.
fn made(result: &Value, field: &str) -> Result<Uuid> {
    result[field].as_str().and_then(|v| v.parse().ok()).ok_or_else(|| Error::internal(format!("Payments answered without its {field}")))
}

/// The share of the price a new booking takes as a deposit, and the payment account it is paid
/// through: for guests' bookings of paid services that take one, where an account is set.
pub(crate) async fn deposit_terms(tx: &mut Tx, tenant: Uuid, doc: &Doc) -> Result<Option<(Decimal, Uuid)>> {
    if s(doc, "source") != Some("Public") || d(doc, "amount") <= Decimal::ZERO {
        return Ok(None);
    }
    let Some(service) = id(doc, "service") else { return Ok(None) };
    let percent: Option<Decimal> = sqlx::query_scalar("select bpay_deposit_percent from e_booking_service where tenant_id = $1 and id = $2")
        .bind(tenant)
        .bind(service)
        .fetch_optional(&mut **tx)
        .await?
        .flatten();
    let account: Option<Uuid> = sqlx::query_scalar("select bpay_payment_account from e_booking_settings where tenant_id = $1 limit 1")
        .bind(tenant)
        .fetch_optional(&mut **tx)
        .await?
        .flatten();
    Ok(match (percent.filter(|p| *p > Decimal::ZERO), account) {
        (Some(p), Some(a)) => Some((p, a)),
        _ => None,
    })
}

/// What the cancellation terms keep of a `deposit` cancelled at `now` for a booking starting at
/// `start`: nothing at least `refund_hours` before it, else `keep_percent` of it.
pub fn kept(deposit: Decimal, start: crate::Instant, now: crate::Instant, refund_hours: i64, keep_percent: Decimal) -> Decimal {
    if now <= start - Duration::hours(refund_hours) { Decimal::ZERO } else { (deposit * keep_percent / Decimal::ONE_HUNDRED).round_dp(2).min(deposit) }
}

/// Until when the deposit's payment page stays open: the booking's own hold, but never shorter than
/// the account's provider keeps a page open (`min_page_minutes`); no hold, the account's own.
pub fn page_until(now: crate::Instant, hold: Option<crate::Instant>, min_page_minutes: Option<i64>) -> Option<crate::Instant> {
    hold.map(|h| h.max(now + Duration::minutes(min_page_minutes.unwrap_or(0))))
}

pub struct BookingHook;

#[async_trait]
impl DocHook for BookingHook {
    /// A booking that takes a deposit waits for it (Bookings has chosen its first status by now).
    async fn before_validate(&self, hc: &mut HookCtx<'_>, doc: &mut Doc) -> Result<()> {
        if doc.contains_key("created_at") || s(doc, "status") != Some("Confirmed") {
            return Ok(());
        }
        if deposit_terms(hc.tx, hc.ctx.tenant, doc).await?.is_some() {
            set(doc, "status", "Pending");
            set(doc, "confirmed_at", Value::Null);
        }
        Ok(())
    }

    async fn after_save(&self, hc: &mut HookCtx<'_>, doc: &Doc, old: Option<&Doc>) -> Result<()> {
        match old {
            None => ask_deposit(hc, doc).await,
            Some(old) if s(doc, "status") == Some("Cancelled") && s(old, "status") != Some("Cancelled") => settle(hc, doc).await,
            _ => Ok(()),
        }
    }
}

/// Invoices a new booking and asks for its deposit as a payment of the settings' account.
async fn ask_deposit(hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
    let Some((percent, account)) = deposit_terms(hc.tx, hc.ctx.tenant, doc).await? else { return Ok(()) };
    if s(doc, "status") == Some("Waitlisted") {
        return Ok(());
    }
    let booking = doc_id(doc)?;
    let (engine, sctx) = (elevated(hc.ctx), sys(hc.ctx));
    // The invoice a confirmed booking would get (the action waits for confirmation; this does not).
    crate::booking::invoice(hc, doc).await?;
    let fresh = hc.kernel.get_tx(&sctx, hc.tx, "Booking", booking, false).await?;
    let invoice = id(&fresh, "sales_invoice").ok_or_else(|| Error::internal("the booking was not invoiced"))?;
    let invoice = hc.kernel.submit_tx(&engine, hc.tx, "SalesInvoice", invoice, None).await?;
    if d(&invoice, "outstanding_amount") <= Decimal::ZERO {
        return Err(Error::internal("nothing to ask for on the booking's invoice"));
    }
    // What the account's provider needs to know, read on the account (never its connection).
    let acc = read(hc.kernel, hc.ctx, hc.tx, READ_ACCOUNT, account).await?;
    let precision = match id(&acc, "currency") {
        Some(c) => hc.kernel.get_tx(&sctx, hc.tx, "Currency", c, false).await?.get("precision").and_then(Value::as_i64).unwrap_or(2),
        None => 2,
    };
    let deposit = (d(&invoice, "grand_total") * percent / Decimal::ONE_HUNDRED).round_dp(precision.clamp(0, 6) as u32);
    let until = page_until(Utc::now(), hold_until(hc.tx, hc.ctx.tenant, &fresh).await?, acc.get("min_page_minutes").and_then(Value::as_i64));
    let values = json!({
        "account": account, "invoice": doc_id(&invoice)?, "amount": money(deposit),
        "description": format!("Deposit for booking {}", s(&fresh, "number").unwrap_or_default()).chars().take(200).collect::<String>(),
        "customer": fresh.get("customer"), "source_entity": "Booking", "source_id": booking.to_string(), "purpose": "deposit",
        "payer_email": fresh.get("guest_email"), "payer_name": fresh.get("guest_name"), "expires_at": until.map(crate::ts),
    });
    let payment = made(&call(hc.kernel, hc.ctx, hc.tx, CREATE, json!({"values": values}), format!("deposit:{booking}")).await?, "id")?;
    let mut v = Doc::new();
    set(&mut v, "bpay_deposit", money(deposit));
    set(&mut v, "bpay_payment", payment.to_string());
    hc.kernel.set_values_tx(&sctx, hc.tx, "Booking", booking, v).await
}

/// A cancelled booking's deposit, by the service's terms.
async fn settle(hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
    // The business let the time go: all of a paid deposit comes back, whatever the terms say of a guest's cancellation.
    settle_with(hc.kernel, hc.ctx, hc.tx, doc, s(doc, "cancelled_by") == Some("Business")).await
}

/// [`settle`]: a payment still open is voided (its invoice cancelled once Payments confirms the
/// void, never here); one that ended has its unpaid invoice cancelled now; one taken is kept in
/// part, the invoice credited for the rest and what was paid beyond what is kept asked back. With
/// `all_back`, a taken deposit comes back whole whatever the terms (the business let the time go).
async fn settle_with(k: &Kernel, ctx: &Ctx, tx: &mut Tx, doc: &Doc, all_back: bool) -> Result<()> {
    let Some(pi) = id(doc, "bpay_payment") else { return Ok(()) };
    let sctx = sys(ctx);
    let engine = elevated(ctx);
    let booking = doc_id(doc)?;
    let payment = read(k, ctx, tx, READ_INTENT, pi).await?;
    let status = s(&payment, "status").unwrap_or_default().to_string();
    let invoice = id(doc, "sales_invoice").ok_or_else(|| Error::internal("a booking with a deposit without its invoice"))?;
    if LIVE.contains(&status.as_str()) {
        if payment.get("closing").is_none_or(Value::is_null) {
            let why = format!("Booking {} no longer holds its time", s(doc, "number").unwrap_or_default());
            call(k, ctx, tx, VOID, json!({"id": pi, "params": {"reason": why}}), format!("deposit-cancel:{booking}")).await?;
        }
        return Ok(());
    }
    if ENDED.contains(&status.as_str()) {
        return cancel_unpaid(k, &engine, tx, invoice).await;
    }
    if doc.get("bpay_kept").is_some_and(|v| !v.is_null()) {
        return Ok(());
    }
    let service = id(doc, "service").ok_or_else(|| Error::internal("booking without service"))?;
    let (hours, keep): (Option<i64>, Option<Decimal>) =
        sqlx::query_as("select bpay_refund_hours, bpay_keep_percent from e_booking_service where tenant_id = $1 and id = $2")
            .bind(ctx.tenant)
            .bind(service)
            .fetch_one(&mut **tx)
            .await?;
    let deposit = d(&payment, "captured_amount");
    let start = time(doc, "start_time").ok_or_else(|| Error::internal("booking without a start"))?;
    let keep = if all_back { Decimal::ZERO } else { kept(deposit, start, Utc::now(), hours.unwrap_or(24), keep.unwrap_or(Decimal::ONE_HUNDRED)) };
    let inv = k.get_tx(&sctx, tx, "SalesInvoice", invoice, false).await?;
    let total = d(&inv, "grand_total");
    let mut v = Doc::new();
    set(&mut v, "bpay_kept", money(keep));
    if keep < total {
        let note = crate::booking::credit(k, ctx, tx, &engine, &inv, (total - keep) / total).await?;
        let owed_back = (-d(&note, "outstanding_amount")).max(Decimal::ZERO).min(deposit);
        if owed_back > Decimal::ZERO {
            let number = s(doc, "number").unwrap_or_default();
            let why = if all_back {
                format!("Booking {number}: the business let its time go, so its whole deposit goes back")
            } else {
                format!("Booking {number} cancelled: {} of its deposit back by the service's terms", owed_back.normalize())
            };
            // The late refund is a step of its own: a booking's cancellation and its late payment never share a key.
            let step = if all_back { "deposit-late-refund" } else { "deposit-refund" };
            let params = |approve: bool| json!({"id": pi, "params": {"amount": money(owed_back), "credit_note": id(&note, "id"), "reason": "Requested by Customer", "note": why, "approve": approve}});
            // The business's own cancellation is approved by Bookings where an administrator granted it that; else, and
            // for a guest's cancellation, a person in Payments approves it. A refused call leaves nothing behind.
            let asked = match all_back {
                true => match call(k, ctx, tx, REFUND, params(true), format!("{step}:{booking}")).await {
                    Err(Error::Forbidden(_)) => call(k, ctx, tx, REFUND, params(false), format!("{step}:{booking}")).await?,
                    other => other?,
                },
                false => call(k, ctx, tx, REFUND, params(false), format!("{step}:{booking}")).await?,
            };
            set(&mut v, "bpay_refund", made(&asked, "refund")?.to_string());
        }
    }
    k.set_values_tx(&sctx, tx, "Booking", booking, v).await
}

/// The booking's invoice cancelled while nothing of it is paid (a deposit that ended unpaid).
async fn cancel_unpaid(k: &Kernel, engine: &Ctx, tx: &mut Tx, invoice: Uuid) -> Result<()> {
    let inv = k.get_tx(&sys(engine), tx, "SalesInvoice", invoice, true).await?;
    if inv.get("docstatus").and_then(Value::as_i64) == Some(1) && d(&inv, "outstanding_amount") == d(&inv, "grand_total") {
        k.cancel_tx(engine, tx, "SalesInvoice", invoice, None).await?;
    }
    Ok(())
}

/// Brings one booking in step with its deposit's payment as it reads now (locked, in `tx`): taken,
/// a Pending booking is confirmed and an Expired one restored at its time when still free, else its
/// whole deposit asked back; ended unpaid, a Pending booking is released and an unpaid invoice of a
/// released or cancelled booking cancelled. `true` when something changed.
async fn follow(k: &Kernel, ctx: &Ctx, tx: &mut Tx, booking: Uuid, now: crate::Instant) -> Result<bool> {
    let b = match k.get_tx(ctx, tx, "Booking", booking, true).await {
        Ok(b) => b,
        Err(Error::NotFound(_)) => return Ok(false),
        Err(e) => return Err(e),
    };
    let Some(pi) = id(&b, "bpay_payment") else { return Ok(false) };
    let payment = read(k, ctx, tx, READ_INTENT, pi).await?;
    let paid = taken(&payment);
    let ended = ENDED.contains(&s(&payment, "status").unwrap_or_default());
    let engine = elevated(ctx);
    Ok(match (s(&b, "status").unwrap_or_default(), paid, ended) {
        ("Pending", true, _) => {
            crate::booking::confirm(k, &engine, tx, &b).await?;
            true
        }
        // Paid after its time was released: back at its time when that is still free and ahead, else the whole deposit
        // goes back, once. The guest is told it is being returned while the refund waits (for a person in Payments,
        // when Bookings holds no grant to approve it), and told it was refunded once Payments says the money left.
        ("Expired", true, _) if b.get("bpay_kept").is_none_or(Value::is_null) => {
            if !crate::booking::restore(k, &engine, tx, &b).await? {
                settle_with(k, ctx, tx, &b, true).await?;
                let settled = k.get_tx(&sys(ctx), tx, "Booking", booking, false).await?;
                let words = if refund_gone(k, ctx, tx, &settled).await? { "Refunded" } else { "Returning" };
                crate::booking::told(k, ctx, tx, &b, words).await?;
            }
            true
        }
        ("Expired", _, _) if s(&b, "last_change") == Some("Returning") => {
            if refund_gone(k, ctx, tx, &b).await? {
                crate::booking::told(k, ctx, tx, &b, "Refunded").await?;
                true
            } else {
                false
            }
        }
        ("Pending", false, true) => {
            crate::booking::expire(k, ctx, tx, &b).await?;
            settle_with(k, ctx, tx, &b, false).await?;
            true
        }
        ("Pending", false, false) if hold_over(tx, ctx.tenant, &b, now).await? => {
            // The time goes back; the payment page may still take the money until it closes (then: restored or refunded).
            crate::booking::expire(k, ctx, tx, &b).await?;
            true
        }
        ("Expired" | "Cancelled", false, true) => {
            let invoice = id(&b, "sales_invoice").ok_or_else(|| Error::internal("a booking with a deposit without its invoice"))?;
            cancel_unpaid(k, &engine, tx, invoice).await?;
            false
        }
        _ => false,
    })
}

/// A payment that took the money and keeps it: Captured and not `late` (a late one, Payments gives back).
fn taken(payment: &Doc) -> bool {
    s(payment, "status") == Some("Captured") && !payment.get("late").is_some_and(|l| l.as_bool().unwrap_or(!l.is_null()))
}

/// Whether the booking's refund (`bpay_refund`) has left, as Payments reads it back.
async fn refund_gone(k: &Kernel, ctx: &Ctx, tx: &mut Tx, b: &Doc) -> Result<bool> {
    let Some(refund) = id(b, "bpay_refund") else { return Ok(false) };
    Ok(GONE.contains(&s(&read(k, ctx, tx, READ_REFUND, refund).await?, "status").unwrap_or_default()))
}

/// Payments' events about deposits: claimed once each, then the payment read and the booking followed
/// (never by the event's own status: it is a hint).
pub struct DepositEvents;

#[async_trait]
impl EventSink for DepositEvents {
    async fn on_event(&self, k: &Kernel, ev: &Event) -> Result<()> {
        let topic = ev.topic.strip_prefix("payments.").unwrap_or_default();
        let ours =
            ev.payload.get("source_entity").and_then(Value::as_str) == Some("Booking") && ev.payload.get("purpose").and_then(Value::as_str) == Some("deposit");
        if !ours || !matches!(topic, "intent_captured" | "intent_capture_reversed" | "intent_voided" | "intent_expired" | "intent_failed") {
            return Ok(());
        }
        let schema = k.registry.schema(ev.tenant_id).await?;
        if !schema.packages.iter().any(|p| p == PACKAGE) {
            return Ok(());
        }
        let Some(booking) = ev.payload.get("source_id").and_then(Value::as_str).and_then(|b| b.parse::<Uuid>().ok()) else { return Ok(()) };
        let ctx = Ctx::system(ev.tenant_id, schema);
        ferrum_kernel::with_retry(|| async {
            let mut tx = k.db.tenant_tx(ev.tenant_id).await?;
            if outbox::first_time(&mut tx, ev.tenant_id, CONSUMER, ev.id).await? {
                follow(k, &ctx, &mut tx, booking, Utc::now()).await?;
                // A deposit taken back by the payer's bank after the booking was confirmed: the booking keeps its time,
                // and its staff member is told, once (this event is claimed once).
                if topic == "intent_capture_reversed"
                    && let Ok(b) = k.get_tx(&ctx, &mut tx, "Booking", booking, true).await
                    && s(&b, "status") == Some("Confirmed")
                {
                    crate::notify::tell_staff(k, &ctx, &mut tx, &b, crate::notify::StaffNote::DepositReversed).await?;
                }
            }
            tx.commit().await?;
            Ok(())
        })
        .await
    }
}

/// Upkeep of deposits, for a workspace with Booking Deposits: every booking waiting on its payment
/// (Pending), released while its payment may still be taken (Expired, nothing kept), or cancelled
/// with an invoice nothing was paid on, is followed by reading its payment, so a lost event changes
/// nothing. Bookings of before Payments (the old `bpay_payment_request` link, no payment) that still
/// wait are released once: their old requests can no longer be paid.
pub(crate) async fn upkeep(k: &Kernel, ctx: &Ctx, now: crate::Instant) -> Result<usize> {
    if !ctx.schema.packages.iter().any(|p| p == PACKAGE) {
        return Ok(0);
    }
    let mut done = old_pending(k, ctx).await?;
    let mut tx = k.db.tenant_tx(ctx.tenant).await?;
    let due: Vec<Uuid> = sqlx::query_scalar(
        "select b.id from e_booking b left join e_sales_invoice si on si.tenant_id = b.tenant_id and si.id = b.sales_invoice \
         where b.tenant_id = $1 and b.bpay_payment is not null and (b.status = 'Pending' \
           or (b.status = 'Expired' and (b.bpay_kept is null or b.last_change = 'Returning')) \
           or (b.status in ('Expired', 'Cancelled') and si.docstatus = 1 and si.outstanding_amount = si.grand_total)) \
         order by b.created_at, b.id limit 200",
    )
    .bind(ctx.tenant)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    for booking in due {
        done += ferrum_kernel::with_retry(|| async {
            let mut tx = k.db.tenant_tx(ctx.tenant).await?;
            let n = follow(k, ctx, &mut tx, booking, now).await?;
            tx.commit().await?;
            Ok(usize::from(n))
        })
        .await?;
    }
    Ok(done)
}

/// The upgrade step: Pending bookings still linked to an old Commerce request (a column the platform
/// keeps after the field went) and to no payment are released, each once, as an unpaid one would be.
async fn old_pending(k: &Kernel, ctx: &Ctx) -> Result<usize> {
    let mut tx = k.db.tenant_tx(ctx.tenant).await?;
    let old: bool = sqlx::query_scalar(
        "select exists (select 1 from information_schema.columns where table_schema = current_schema() and table_name = 'e_booking' \
         and column_name = 'bpay_payment_request')",
    )
    .fetch_one(&mut *tx)
    .await?;
    let ids: Vec<Uuid> = if old {
        sqlx::query_scalar(
            "select id from e_booking where tenant_id = $1 and status = 'Pending' and bpay_payment_request is not null and bpay_payment is null \
             order by created_at, id limit 200",
        )
        .bind(ctx.tenant)
        .fetch_all(&mut *tx)
        .await?
    } else {
        vec![]
    };
    tx.commit().await?;
    let mut n = 0;
    for booking in ids {
        let mut tx = k.db.tenant_tx(ctx.tenant).await?;
        let b = k.get_tx(ctx, &mut tx, "Booking", booking, true).await?;
        if s(&b, "status") == Some("Pending") {
            crate::booking::expire(k, ctx, &mut tx, &b).await?;
            n += 1;
        }
        tx.commit().await?;
    }
    Ok(n)
}

/// Whether the hold of a Pending booking's unpaid deposit ran out by `now`.
async fn hold_over(tx: &mut Tx, tenant: Uuid, b: &Doc, now: crate::Instant) -> Result<bool> {
    Ok(hold_until(tx, tenant, b).await?.is_some_and(|t| t <= now))
}

/// Until when the time of a Pending booking is held for its unpaid deposit: its service's hold
/// minutes, or the settings', from when it was booked (none set: no hold, only the payment page's own end).
async fn hold_until(tx: &mut Tx, tenant: Uuid, b: &Doc) -> Result<Option<crate::Instant>> {
    let minutes: Option<i64> = sqlx::query_scalar(
        "select coalesce(sv.bpay_hold_minutes, (select bpay_hold_minutes from e_booking_settings where tenant_id = $1 limit 1)) \
         from e_booking_service sv where sv.tenant_id = $1 and sv.id = $2",
    )
    .bind(tenant)
    .bind(id(b, "service"))
    .fetch_optional(&mut **tx)
    .await?
    .flatten();
    Ok(match (minutes, time(b, "created_at")) {
        (Some(m), Some(at)) => Some(at + Duration::minutes(m)),
        _ => None,
    })
}

/// The deposit's state in the guest's words (the page's and the mail's): to pay, paid, or over.
fn shown(payment: &Doc, payable: bool) -> &'static str {
    match s(payment, "status").unwrap_or_default() {
        "Captured" => "Paid",
        _ if payable => "Initiated",
        "Expired" => "Expired",
        "Failed" => "Failed",
        _ => "Cancelled",
    }
}

/// What a guest sees of their booking's deposit: how much, the way to pay it while it is due, and
/// until when (`pay_by`: the earlier of the hold and the page's end while the time is held, the
/// page's end once it was released).
pub async fn guest_view(k: &Kernel, ctx: &Ctx, tx: &mut Tx, b: &Doc) -> Result<Value> {
    let Some(pi) = id(b, "bpay_payment") else { return Ok(Value::Null) };
    let sctx = sys(ctx);
    let Ok(payment) = read(k, ctx, tx, READ_INTENT, pi).await else { return Ok(Value::Null) };
    let payable = LIVE.contains(&s(&payment, "status").unwrap_or_default()) && payment.get("closing").is_none_or(Value::is_null);
    let expires = time(&payment, "expires_at");
    let pay_by = match (payable, s(b, "status")) {
        (true, Some("Pending")) => [expires, hold_until(tx, ctx.tenant, b).await?].into_iter().flatten().min(),
        (true, Some("Expired")) => expires,
        _ => None,
    };
    let currency = match id(&payment, "currency") {
        Some(c) => k.get_tx(&sctx, tx, "Currency", c, false).await.ok().and_then(|c| c.get("code").cloned()),
        None => None,
    };
    Ok(json!({
        "amount": money(d(b, "bpay_deposit")), "currency": currency, "status": shown(&payment, payable),
        "payment_url": if payable { payment.get("pay_url").cloned() } else { None }, "kept": b.get("bpay_kept"),
        "pay_by": pay_by.map(crate::ts),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use std::str::FromStr;

    #[test]
    fn the_page_stays_open_at_least_as_long_as_the_provider_needs() {
        let now = Utc.with_ymd_and_hms(2026, 12, 3, 10, 0, 0).unwrap();
        let hold = now + Duration::minutes(10);
        assert_eq!(page_until(now, Some(hold), Some(30)), Some(now + Duration::minutes(30)), "a ten-minute hold, a thirty-minute page");
        assert_eq!(page_until(now, Some(hold), Some(5)), Some(hold));
        assert_eq!(page_until(now, None, Some(30)), None, "no hold: the account's own");
    }

    #[test]
    fn a_late_capture_is_not_taken() {
        let p = |v: Value| match v {
            Value::Object(m) => m,
            _ => Doc::new(),
        };
        assert!(taken(&p(json!({"status": "Captured", "late": false}))));
        assert!(taken(&p(json!({"status": "Captured"}))));
        assert!(!taken(&p(json!({"status": "Captured", "late": true}))), "Payments gives a late one back");
        assert!(!taken(&p(json!({"status": "Awaiting Payer"}))));
    }

    #[test]
    fn the_terms_keep_their_share_only_late() {
        let n = |v: &str| Decimal::from_str(v).unwrap();
        let start = Utc.with_ymd_and_hms(2026, 11, 20, 10, 0, 0).unwrap();
        assert_eq!(kept(n("300"), start, start - Duration::hours(49), 48, n("100")), n("0"), "two days ahead: all back");
        assert_eq!(kept(n("300"), start, start - Duration::hours(48), 48, n("100")), n("0"), "on the dot is in time");
        assert_eq!(kept(n("300"), start, start - Duration::hours(47), 48, n("100")), n("300"));
        assert_eq!(kept(n("300"), start, start - Duration::hours(1), 48, n("50")), n("150"));
        assert_eq!(kept(n("100.01"), start, start, 1, n("50")), n("50.00"), "half of 100.01, to the cent");
    }
}
