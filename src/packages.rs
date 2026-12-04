//! Paying a booking with what its client holds (S3-9): a package of sessions or an account of money their customer
//! holds, or a gift card by its code; what a package paid goes back onto it when the booking is let go in time.
//!
//! The value is ERP's (its stored value accounts and their ledger): Bookings asks ERP's operations through the
//! platform's gate in the booking's own transaction (the `uses` of `packages/bookings/package.yaml`), never its tables.
//! A person's own questions and payments go with their context, so ERP applies its customer rule to them; each taking
//! and each giving back is done once, under the booking's row lock and its effect key (`package:{booking}`,
//! `card:{booking}`, `package-back:{booking}`). A card's code and PIN are secret parameters: never logged nor stored.

use crate::booking::ACTIVE;
use crate::{doc_id, obj};
use ferrum_domain::util::{d, elevated, id, money, s, sys};
use ferrum_kernel::capability::Invocation;
use ferrum_kernel::{Ctx, Doc, Error, HookCtx, Kernel, Result, Tx};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use uuid::Uuid;

/// ERP's operations this module asks, each declared in the package's `uses`.
pub(crate) const OPTIONS: &str = "selling.sales_invoice.stored_value_options";
pub(crate) const REDEEM_HELD: &str = "accounting.stored_value_account.redeem_held";
pub(crate) const REFUND_HELD: &str = "accounting.stored_value_account.refund_held";
pub(crate) const PROVE: &str = "accounting.stored_value_kind.prove";
pub(crate) const REDEEM: &str = "accounting.stored_value_kind.redeem";

/// ERP's operation `inv` as Bookings, for `ctx`'s person, in `tx`: its result.
async fn call(k: &Kernel, ctx: &Ctx, tx: &mut Tx, inv: Invocation) -> Result<Value> {
    Ok(k.call_tx(&crate::keys::handle(k)?, ctx, tx, &inv).await?.result)
}

/// The booking read again under its row lock, while it still holds its time.
async fn locked(k: &Kernel, ctx: &Ctx, tx: &mut Tx, booking: &Doc) -> Result<Doc> {
    let b = k.get_tx(&sys(ctx), tx, "Booking", doc_id(booking)?, true).await?;
    if !ACTIVE.contains(&s(&b, "status").unwrap_or_default()) {
        return Err(Error::invalid("only a pending or confirmed booking is paid this way"));
    }
    Ok(b)
}

/// The booking's submitted invoice: made now when it has none (or only a cancelled one), and submitted as the engine
/// when it is a draft, as Booking Deposits does for a deposit.
async fn invoiced(hc: &mut HookCtx<'_>, booking: &Doc) -> Result<Uuid> {
    let (engine, sctx) = (elevated(hc.ctx), sys(hc.ctx));
    let bid = doc_id(booking)?;
    let current = match id(booking, "sales_invoice") {
        Some(i) => Some(hc.kernel.get_tx(&sctx, hc.tx, "SalesInvoice", i, false).await?).filter(|inv| inv.get("docstatus").and_then(Value::as_i64) != Some(2)),
        None => None,
    };
    let inv = match current {
        Some(inv) => inv,
        None => {
            // Made by the engine: a guest holds no right on invoices, and the booking says what it is for.
            let mut ehc = HookCtx { kernel: hc.kernel, ctx: &engine, tx: &mut *hc.tx, entity: hc.entity };
            crate::booking::invoice(&mut ehc, booking).await?;
            let fresh = hc.kernel.get_tx(&sctx, hc.tx, "Booking", bid, false).await?;
            let made = id(&fresh, "sales_invoice").ok_or_else(|| Error::internal("the booking was not invoiced"))?;
            hc.kernel.get_tx(&sctx, hc.tx, "SalesInvoice", made, false).await?
        }
    };
    let invoice = doc_id(&inv)?;
    if inv.get("docstatus").and_then(Value::as_i64) == Some(0) {
        hc.kernel.submit_tx(&engine, hc.tx, "SalesInvoice", invoice, None).await?;
    }
    Ok(invoice)
}

/// `package_options`: the accounts the booking's customer holds that can pay it now (ERP answers by its customer rule
/// for the caller), earliest expiring first; nothing is paid.
pub(crate) async fn options(hc: &mut HookCtx<'_>, doc: &Doc) -> Result<Value> {
    let b = locked(hc.kernel, hc.ctx, hc.tx, doc).await?;
    let invoice = invoiced(hc, &b).await?;
    let answer = call(hc.kernel, hc.ctx, hc.tx, Invocation::new(OPTIONS, json!({"id": invoice}))).await?;
    let accounts: Vec<Value> = answer["accounts"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|a| json!({"account": a["account"], "kind_name": a["kind_name"], "shown": a["shown"], "can_pay": a["can_pay"], "unit_name": a["unit_name"], "expires_on": a["expires_on"]}))
        .collect();
    Ok(json!({"accounts": accounts}))
}

/// `pay_from_package {account}`: the booking's invoice paid from that account, which its customer holds, once.
pub(crate) async fn pay_from_package(hc: &mut HookCtx<'_>, doc: &Doc, params: &Value) -> Result<Value> {
    let account: Uuid =
        params.get("account").and_then(Value::as_str).and_then(|a| a.trim().parse().ok()).ok_or_else(|| Error::field("account", "is required"))?;
    let b = locked(hc.kernel, hc.ctx, hc.tx, doc).await?;
    let booking = doc_id(&b)?;
    if id(&b, "paid_from").is_some() {
        return Err(Error::Conflict("this booking is already paid from a package".into()));
    }
    if deposit_under_way(hc.kernel, hc.ctx, hc.tx, &b).await? {
        return Err(Error::invalid("this booking's deposit is being paid another way"));
    }
    let invoice = invoiced(hc, &b).await?;
    // ERP takes what the invoice needs, up to what the account has free; its refusals are the caller's to read.
    let inv = Invocation::new(REDEEM_HELD, json!({"id": account, "params": {"invoice": invoice}})).key(format!("package:{booking}"));
    let answer = call(hc.kernel, hc.ctx, hc.tx, inv).await?;
    let units = answer.get("units").cloned().filter(|u| !u.is_null());
    let paid = obj(json!({"paid_from": account.to_string(), "paid_units": units, "paid_entry": answer.get("entry")}));
    hc.kernel.set_values_tx(&sys(hc.ctx), hc.tx, "Booking", booking, paid).await?;
    Ok(json!({"payment": answer.get("payment"), "amount": answer.get("amount"), "units": units, "balance": answer.get("balance")}))
}

/// With Booking Deposits: a deposit payment that is open or was taken (the booking is being paid through Payments).
async fn deposit_under_way(k: &Kernel, ctx: &Ctx, tx: &mut Tx, b: &Doc) -> Result<bool> {
    let (true, Some(pi)) = (ctx.schema.packages.iter().any(|p| p == crate::payments::PACKAGE), id(b, "bpay_payment")) else { return Ok(false) };
    let payment = crate::payments::read(k, ctx, tx, crate::payments::READ_INTENT, pi).await?;
    let status = s(&payment, "status").unwrap_or_default();
    Ok(crate::payments::LIVE.contains(&status) || status == "Captured")
}

/// `pay_with_gift_card {code, pin}`: the card of the settings' kind pays what the invoice owes, up to its balance, once.
pub(crate) async fn pay_with_gift_card(hc: &mut HookCtx<'_>, doc: &Doc, params: &Value) -> Result<Value> {
    let code =
        params.get("code").and_then(Value::as_str).map(str::trim).filter(|c| !c.is_empty()).ok_or_else(|| Error::field("code", "is required"))?.to_string();
    let pin = params.get("pin").and_then(Value::as_str).map(str::trim).filter(|p| !p.is_empty()).map(str::to_string);
    let b = locked(hc.kernel, hc.ctx, hc.tx, doc).await?;
    let booking = doc_id(&b)?;
    let kind: Option<Uuid> = sqlx::query_scalar("select gift_card_kind from e_booking_settings where tenant_id = $1 limit 1")
        .bind(hc.ctx.tenant)
        .fetch_optional(&mut **hc.tx)
        .await?
        .flatten();
    let kind = kind.ok_or_else(|| Error::invalid("this business takes no gift cards"))?;
    let invoice = invoiced(hc, &b).await?;
    let key = format!("card:{booking}");
    let proved = Invocation::new(PROVE, json!({"id": kind, "params": {"operation": "redeem", "code": code, "pin": pin, "key": key}}));
    let proof = call(hc.kernel, hc.ctx, hc.tx, proved).await?["proof"].clone();
    let redeem = Invocation::new(REDEEM, json!({"id": kind, "params": {"proof": proof, "invoice": invoice}})).key(key);
    let answer = call(hc.kernel, hc.ctx, hc.tx, redeem).await?;
    let inv = hc.kernel.get_tx(&sys(hc.ctx), hc.tx, "SalesInvoice", invoice, false).await?;
    Ok(
        json!({"payment": answer.get("payment"), "amount": answer.get("amount"), "balance": answer.get("balance"), "still_owed": money(d(&inv, "outstanding_amount"))}),
    )
}

/// A cancelled booking paid from a package: let go `in_time`, the invoice is credited and what the package paid goes
/// back onto it (the units, or the money), once; late, the package keeps it spent. Reads the booking under its lock.
pub(crate) async fn give_back(k: &Kernel, ctx: &Ctx, tx: &mut Tx, booking: Uuid, in_time: bool) -> Result<()> {
    let sctx = sys(ctx);
    let b = k.get_tx(&sctx, tx, "Booking", booking, true).await?;
    let Some(account) = id(&b, "paid_from") else { return Ok(()) };
    if !in_time || b.get("paid_back").and_then(Value::as_bool).unwrap_or(false) {
        return Ok(());
    }
    let invoice = id(&b, "sales_invoice").ok_or_else(|| Error::internal("a booking paid from a package without its invoice"))?;
    let inv = k.get_tx(&sctx, tx, "SalesInvoice", invoice, false).await?;
    let note = crate::booking::credit(k, ctx, tx, &elevated(ctx), &inv, Decimal::ONE).await?;
    let mut params = json!({"credit_note": id(&note, "id")});
    // An account of money takes the credit left; one of units says how many come back.
    if let Some(units) = b.get("paid_units").filter(|u| !u.is_null()) {
        params["units"] = units.clone();
    }
    let back = Invocation::new(REFUND_HELD, json!({"id": account, "params": params})).key(format!("package-back:{booking}"));
    call(k, &sctx, tx, back).await?;
    k.set_values_tx(&sctx, tx, "Booking", booking, obj(json!({"paid_back": true}))).await
}
