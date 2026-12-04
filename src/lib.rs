//! Bookings: appointment scheduling — services, staff and resources, availability, a public booking
//! page, reminders, reschedules and paid bookings.
//!
//! * `engine`: the pure availability engine (time zones, DST, buffers, seats, resources, fairness).
//! * `calendar`: its inputs from the database and the row locks that serialize bookings.
//! * `booking`: the Booking hook and actions (confirm, reschedule, cancel, complete, no-show,
//!   invoice, guest link) and the class waitlist.
//! * `setup`: hooks on services (`find_slots`), staff (calendar feed links), time off, settings.
//! * `site`: the public booking page endpoints (its pages are the interface's, `ui/`); `notify`:
//!   notifications and reminders, each sent once, from maintenance; `reports`: volume, attendance
//!   and utilization.
//!
//! Hooks are registered per entity, so a tenant without the `bookings` package never runs them.

mod booking;
mod calendar;
mod calendar_sync;
mod departures;
pub mod engine;
mod feedback;
mod ics;
mod keys;
mod memberships;
mod notify;
mod packages;
mod payments;
mod reports;
mod series;
mod session;
mod settings;
mod setup;
mod site;
mod slots;
mod token;
mod video;

use chrono::{DateTime, SecondsFormat, Utc};
use chrono_tz::Tz;
use ferrum_domain::reports::ReportSource;
use ferrum_kernel::{Doc, Error, HookRegistry, Kernel, Result};
use serde_json::Value;
use std::sync::Arc;
use uuid::Uuid;

include!(concat!(env!("OUT_DIR"), "/packages.rs"));
include!(concat!(env!("OUT_DIR"), "/ui.rs"));

/// An instant (stored as `timestamptz`).
pub type Instant = DateTime<Utc>;

/// This app's manifest (`app.yaml`).
pub const MANIFEST: &str = include_str!("../app.yaml");

/// This app's metadata packages, embedded at build time.
pub fn packages() -> std::result::Result<Vec<ferrum_meta::Package>, ferrum_meta::MetaError> {
    ferrum_meta::catalog::load_embedded(EMBEDDED)
}

/// Registers this app's document hooks and its public endpoints.
/// Call it inside the platform's registration of the app, `hooks.app("bookings", …)`: it takes its own vault handle
/// there, which reads its secret fields (`keys.rs`).
pub fn register(hooks: &mut HookRegistry) {
    let site: Arc<dyn ferrum_kernel::Site> = Arc::new(site::BookingSite);
    keys::remember(&site, hooks.vault());
    hooks
        .register("Booking", Arc::new(booking::BookingHook))
        .register("BookingService", Arc::new(setup::ServiceHook))
        .register("BookingSession", Arc::new(session::SessionHook))
        .register("BookingLocation", Arc::new(setup::LocationHook))
        .register("BookingStaff", Arc::new(setup::StaffHook))
        .register("StaffTimeOff", Arc::new(setup::TimeOffHook))
        .register("BookingResource", Arc::new(setup::ResourceHook))
        .register("BookingSettings", Arc::new(setup::SettingsHook))
        .add_site("bookings", site)
        .add_event_sink(Arc::new(departures::Departures))
        // Payments' events about deposits (the sink itself looks only where Booking Deposits is installed).
        .add_event_sink(Arc::new(payments::DepositEvents))
        // Comms' word that a person's busy times changed (the sink looks only where `bookings_comms` is installed).
        .add_event_sink(Arc::new(calendar_sync::BusyChanged))
        // Forms' word that a booking's survey was answered (only where `bookings_forms` adds the score's fields).
        .add_event_sink(Arc::new(feedback::Score));
    // The connector with Payments: only where Booking Deposits is installed.
    // The connector with Forms: a survey when a booking is completed.
    hooks.scoped(&[feedback::PACKAGE.to_string()], |h| {
        h.register("Booking", Arc::new(feedback::Feedback));
    });
    hooks.scoped(&[payments::PACKAGE.to_string()], |h| {
        h.register("Booking", Arc::new(payments::BookingHook));
    });
    // The connector with Finance: only where Booking Memberships is installed.
    hooks.scoped(&[memberships::PACKAGE.to_string()], |h| {
        h.register("Booking", Arc::new(memberships::Members));
    });
}

/// The manifest of the connector app with Payments (`connectors/payments/app.yaml`): its package is
/// `bookings_payments`, its code this crate's. It ships with Bookings.
pub const CONNECTOR_MANIFEST: &str = include_str!("../connectors/payments/app.yaml");

/// The manifest of the connector app with Finance (`connectors/memberships/app.yaml`): its package is
/// `bookings_memberships`, its code this crate's. It ships with Bookings.
pub const MEMBERSHIPS_MANIFEST: &str = include_str!("../connectors/memberships/app.yaml");

/// Gives back onto its package what a cancelled booking took from it, when it was let go in time (by the business, or
/// before the cancellation window), once (`packages.rs`). It runs as part of every cancellation; it is offered here so a
/// second run can be shown to change nothing.
pub async fn give_back(k: &Kernel, tenant: Uuid, booking: Uuid) -> Result<()> {
    let ctx = ferrum_kernel::Ctx::system(tenant, k.registry.schema(tenant).await?);
    let mut tx = k.db.tenant_tx(tenant).await?;
    let b = k.get_tx(&ctx, &mut tx, "Booking", booking, true).await?;
    if ferrum_domain::util::s(&b, "status") != Some("Cancelled") {
        return Ok(());
    }
    let st = settings::load(&mut tx, tenant).await?;
    let st = match ferrum_domain::util::id(&b, "service") {
        Some(sid) => match calendar::service(&mut tx, tenant, sid).await? {
            Some(svc) => st.for_service(&svc),
            None => st,
        },
        None => st,
    };
    let in_time = ferrum_domain::util::s(&b, "cancelled_by") == Some("Business")
        || matches!((time(&b, "cancelled_at"), time(&b, "start_time")), (Some(at), Some(start)) if at <= start - st.cancel_window);
    packages::give_back(k, &ctx, &mut tx, booking, in_time).await?;
    tx.commit().await?;
    Ok(())
}

/// The manifest of the connector app with Mail, Chat and Calendar (`connectors/comms/app.yaml`): its package is
/// `bookings_comms` (meetings, guest mail, staff calendars), its code this crate's.
pub const COMMS_CONNECTOR_MANIFEST: &str = include_str!("../connectors/comms/app.yaml");

/// The manifest of the connector app with Forms (`connectors/forms/app.yaml`): its package is `bookings_forms`.
pub const FORMS_CONNECTOR_MANIFEST: &str = include_str!("../connectors/forms/app.yaml");

/// This app's reports.
pub fn reports() -> Vec<Arc<dyn ReportSource>> {
    vec![Arc::new(reports::BookingReports)]
}

/// Periodic upkeep of one workspace: the platform runs it about once a minute, on whichever replica is free; it must be
/// idempotent and cheap.
pub async fn maintenance(k: &Kernel, tenant: Uuid) -> Result<()> {
    maintenance_at(k, tenant, Utc::now()).await
}

/// [`maintenance`] as of `now` (tests move the clock): send change notices and due reminders, close waitlists of
/// started classes, fill freed class seats, purge expired guest links and read staff members' outside calendars whose
/// turn has come. A failing step is logged and does not stop the other; the first error is returned.
pub async fn maintenance_at(k: &Kernel, tenant: Uuid, now: Instant) -> Result<()> {
    let schema = k.registry.schema(tenant).await?;
    let mut first_error: Option<Error> = None;
    match notify::run(k, tenant, schema.clone(), now).await {
        Ok(round) if round != notify::Round::default() => tracing::info!(%tenant, ?round, "bookings maintenance"),
        Ok(_) => {}
        Err(e) => {
            first_error.get_or_insert(e);
        }
    }
    if let Err(e) = calendar_sync::read_due(k, tenant, schema, now).await {
        tracing::warn!(%tenant, "staff calendars: {e}");
        first_error.get_or_insert(e);
    }
    first_error.map_or(Ok(()), Err)
}

/// RFC 3339 UTC with milliseconds, the kernel's canonical date-time form.
pub(crate) fn ts(t: Instant) -> String {
    t.to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub(crate) fn time(doc: &Doc, k: &str) -> Option<Instant> {
    ferrum_domain::util::s(doc, k).and_then(|v| ferrum_kernel::value::parse_datetime(v).ok())
}

/// A whole-number field (missing or empty reads as 0).
pub(crate) fn int(doc: &Doc, k: &str) -> i64 {
    doc.get(k).and_then(Value::as_i64).unwrap_or(0)
}

pub(crate) fn obj(v: Value) -> Doc {
    match v {
        Value::Object(m) => m,
        _ => Doc::new(),
    }
}

pub(crate) fn doc_id(doc: &Doc) -> Result<Uuid> {
    ferrum_domain::util::id(doc, "id").ok_or_else(|| Error::internal("record without id"))
}

/// `Mon 2 Nov 2026, 10:00 (Asia/Kolkata)`.
pub(crate) fn when(t: Instant, tz: Tz) -> String {
    format!("{} ({})", t.with_timezone(&tz).format("%a %-d %b %Y, %H:%M"), tz.name())
}

#[cfg(test)]
mod tests {
    use super::payments;

    #[test]
    fn packages_are_valid() {
        let mut all = ferrum_domain::packages().expect("platform packages");
        all.extend(ferrum_app_erp::packages().expect("ERP's packages"));
        // Booking Deposits are payments of Payments'.
        all.extend(ferrum_app_payments::packages().expect("Payments' packages"));
        // Booking Memberships ask ERP's Finance.
        all.extend(ferrum_finance::packages().expect("Finance's packages"));
        all.extend(ferrum_app_comms::packages().expect("Comms' packages"));
        all.extend(ferrum_app_forms::packages().expect("Forms' packages"));
        all.extend(super::packages().expect("app packages"));
        let catalog = ferrum_meta::Catalog::from_packages(all).unwrap_or_else(|e| panic!("{e}"));
        let with_deposits = ferrum_meta::effective::build(&catalog, &["bookings".into(), "payments".into(), payments::PACKAGE.into()], &[], 1)
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(with_deposits.entity("Booking").is_some_and(|b| b.field("bpay_payment").is_some()), "the connector's fields");
        // What it calls of Payments is what its package declares, at the versions it was built for.
        let uses: Vec<(&str, &str)> =
            catalog.package(payments::PACKAGE).unwrap().manifest.uses.iter().map(|u| (u.capability.as_str(), u.version.as_str())).collect();
        assert_eq!(
            uses,
            [
                (payments::CREATE, "^0.1"),
                (payments::VOID, "^0.1"),
                (payments::REFUND, "^0.1"),
                (payments::READ_INTENT, "^0.1"),
                (payments::READ_ACCOUNT, "^0.1"),
                (payments::READ_REFUND, "^0.1")
            ]
        );
        assert!(super::CONNECTOR_MANIFEST.contains("packages: [bookings_payments]"));
        assert!(super::COMMS_CONNECTOR_MANIFEST.contains("packages: [bookings_comms]"));
        assert!(super::FORMS_CONNECTOR_MANIFEST.contains("packages: [bookings_forms]"));
        assert!(super::MEMBERSHIPS_MANIFEST.contains("packages: [bookings_memberships]"));
        let one = |package: &str| -> Vec<(String, String)> {
            catalog.package(package).unwrap().manifest.uses.iter().map(|u| (u.capability.clone(), u.version.clone())).collect()
        };
        assert_eq!(one(crate::feedback::PACKAGE), [(crate::feedback::SEND.to_string(), "^0.2".to_string())]);
        assert_eq!(one(crate::memberships::PACKAGE), [(crate::memberships::HOLDS.to_string(), "^0.3".to_string())]);
        let comms: Vec<&str> = catalog.package(crate::video::PACKAGE).unwrap().manifest.uses.iter().map(|u| u.capability.as_str()).collect();
        assert_eq!(
            comms,
            [
                crate::video::OPEN,
                crate::video::RESCHEDULE,
                crate::video::GUEST_LINK,
                crate::video::END,
                "comms.communication.create",
                "comms.calendar.list",
                "comms.calendar.busy",
                "comms.calendar_event.create",
                "comms.calendar_event.update"
            ]
        );
        // What it asks of ERP, too.
        let own: Vec<(&str, &str)> = catalog.package("bookings").unwrap().manifest.uses.iter().map(|u| (u.capability.as_str(), u.version.as_str())).collect();
        assert_eq!(
            own,
            [
                (crate::booking::CUSTOMER_FOR, "^0.2"),
                (crate::booking::CUSTOMERS_OF, "^0.2"),
                (crate::packages::OPTIONS, "^0.2.5"),
                (crate::packages::REDEEM_HELD, "^0.4.4"),
                (crate::packages::REFUND_HELD, "^0.4.4"),
                (crate::packages::PROVE, "^0.4"),
                (crate::packages::REDEEM, "^0.4"),
            ]
        );
        let schema = ferrum_meta::effective::build(&catalog, &["bookings".to_string()], &[], 1).unwrap_or_else(|e| panic!("{e}"));
        assert!(schema.warnings.is_empty(), "{:?}", schema.warnings);
        assert!(schema.entity("BookingSettings").is_some_and(|e| e.secret_fields().count() == 1));
        let booking = schema.entity("Booking").expect("Booking");
        assert_eq!(booking.table, "e_booking");
        assert_eq!(schema.entity("BookingSession").expect("BookingSession").table, "e_booking_session");
        assert!(schema.entity("BookingService").is_some_and(|e| e.field("sessions_only").is_some()));
        for action in [
            "repeat",
            "cancel_series",
            "confirm",
            "reschedule",
            "cancel_booking",
            "complete",
            "mark_no_show",
            "make_sales_invoice",
            "guest_link",
            "package_options",
            "pay_from_package",
            "pay_with_gift_card",
        ] {
            assert!(booking.def.actions.iter().any(|a| a.name == action), "{action}");
        }
        assert!(schema.roles.iter().any(|r| r.name == "Bookings Manager") && schema.roles.iter().any(|r| r.name == "Bookings User"));
        // Every customer of the portal holds Booking Guest (S4-B1); the settings let other sites show the page.
        assert!(schema.roles.iter().any(|r| r.name == "Booking Guest" && r.portal && r.portal_default));
        assert!(schema.entity("BookingSettings").is_some_and(|e| e.def.actions.iter().any(|a| a.name == "allow_embedding") && e.field("brand").is_some()));
        assert!(super::MANIFEST.contains("packages: [bookings]"));
    }

    #[test]
    fn the_interface_is_a_release_the_platform_takes() {
        let m = ferrum_apps::AppManifest::parse(super::MANIFEST).expect("app.yaml");
        assert_eq!(m.routes(), vec![("bookings".to_string(), vec![])]);
        // The booking page guests use is open to anyone with its address, below the app's own route.
        assert_eq!(m.public_paths(), vec!["bookings/book"]);
        let files = super::UI.iter().map(|(p, b)| (p.to_string(), b.to_vec())).collect();
        let ui = ferrum_apps::ui::prepare("bookings", files).expect("ui/dist is an interface release");
        assert!(super::UI.iter().any(|(p, _)| *p == "index.html") && !super::UI.iter().any(|(p, _)| p.starts_with('.')), "{}", ui.digest);
    }

    #[test]
    fn times_read_in_a_zone() {
        let t = chrono::DateTime::parse_from_rfc3339("2026-11-02T04:30:00Z").unwrap().with_timezone(&chrono::Utc);
        assert_eq!(super::when(t, "Asia/Kolkata".parse().unwrap()), "Mon 2 Nov 2026, 10:00 (Asia/Kolkata)");
        assert_eq!(super::ts(t), "2026-11-02T04:30:00.000Z");
    }
}
