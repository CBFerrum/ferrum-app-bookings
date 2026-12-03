//! Booking Memberships (the `bookings_memberships` package, with ERP's Finance): a service may be for members only, or
//! cheaper for them. A member is a customer whose subscription of Finance gives the service's Subscription Access,
//! asked of Finance through the platform's gate (`finance.subscription_access.holds`) when the booking is made. When
//! Finance cannot answer, a members-only service is closed (nobody gets in unasked) and any other is booked at its price.

use crate::obj;
use async_trait::async_trait;
use ferrum_domain::util::{d, elevated, id, money, sys};
use ferrum_kernel::capability::Invocation;
use ferrum_kernel::{Doc, DocHook, Error, HookCtx, Result};
use rust_decimal::Decimal;
use serde_json::{Value, json};

pub(crate) const PACKAGE: &str = "bookings_memberships";
/// Finance's operation it asks, declared in its package's `uses`.
pub(crate) const HOLDS: &str = "finance.subscription_access.holds";

pub struct Members;

#[async_trait]
impl DocHook for Members {
    /// A new booking (the base hook has set its service, customer, rate and seats by now).
    async fn before_validate(&self, hc: &mut HookCtx<'_>, doc: &mut Doc) -> Result<()> {
        if doc.contains_key("created_at") {
            return Ok(());
        }
        let Some(service) = id(doc, "service") else { return Ok(()) };
        let svc = hc.kernel.get_tx(&sys(hc.ctx), hc.tx, "BookingService", service, false).await?;
        let Some(access) = id(&svc, "bmem_access") else { return Ok(()) };
        let members_only = svc.get("bmem_members_only").and_then(Value::as_bool).unwrap_or(false);
        let holds = match id(doc, "customer") {
            None => Some(false),
            // For the booking's own customer: an app's question about a named customer, asked elevated.
            Some(customer) => {
                let ask = Invocation::new(HOLDS, json!({"id": access, "params": {"customer": customer}}));
                match hc.kernel.call_tx(&crate::keys::handle(hc.kernel)?, &elevated(hc.ctx), hc.tx, &ask).await {
                    Ok(r) => Some(r.result["holds"].as_bool().unwrap_or(false)),
                    Err(e @ (Error::Retryable(_) | Error::Db(_))) => return Err(e),
                    Err(e) => {
                        tracing::warn!(tenant = %hc.ctx.tenant, "membership could not be checked: {e}");
                        None
                    }
                }
            }
        };
        let Some(holds) = holds else {
            if members_only {
                return Err(Error::invalid("membership cannot be checked right now: this service cannot be booked online"));
            }
            return Ok(());
        };
        if members_only && !holds {
            let join: Option<String> = sqlx::query_scalar("select bmem_join_url from e_booking_settings where tenant_id = $1 limit 1")
                .bind(hc.ctx.tenant)
                .fetch_optional(&mut **hc.tx)
                .await?
                .flatten();
            let join = join.map(|u| u.trim().to_string()).filter(|u| !u.is_empty());
            return Err(Error::invalid(match join {
                Some(url) => format!("this service is for members. Join at {url}"),
                None => "this service is for members".to_string(),
            }));
        }
        if holds && svc.get("bmem_member_rate").is_some_and(|r| !r.is_null()) {
            let rate = d(&svc, "bmem_member_rate");
            let seats = doc.get("seats").and_then(Value::as_i64).unwrap_or(1);
            doc.extend(obj(json!({"rate": money(rate), "amount": money(rate * Decimal::from(seats))})));
        }
        Ok(())
    }
}
