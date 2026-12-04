//! Bookings end to end against a real PostgreSQL (`FERRUM_BOOKINGS_TEST_DATABASE_URL`, default
//! `postgres://ferrum:ferrum@localhost:5432/ferrum_bookings_test`). The database is reset first.
//!
//! A spa in Pune (workspace zone Asia/Kolkata) sets up its calendar: Asha works in Pune with a
//! lunch break, Ben in London; massages need one of two rooms and a clean-up buffer; yoga is a
//! class in the studio. Guests book through the public endpoints exactly as a booking page would
//! (any staff, intake answers, honeypot, refusals), manage their bookings by token (reschedule,
//! cancel, windows), race each other for the same slot and the last class seats, join and leave
//! waitlists. Maintenance sends every notice and reminder exactly once — in-app, then by email once
//! the Mail app is installed — staff see their own bookings only, invoices bill the booked price
//! exactly once, calendar feeds are signed, and the reports add up.

use chrono::{DateTime, Duration, NaiveDate, SecondsFormat, TimeZone, Utc};
use chrono_tz::Tz;
use ferrum_kernel::tenant::NewTenant;
use ferrum_kernel::{Ctx, Db, DbConfig, Doc, Error, HookRegistry, Kernel, KernelSettings, ListQuery, Site, SiteRequest, SiteResponse};
use ferrum_meta::Catalog;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use uuid::Uuid;

const WEEK: [&str; 7] = ["Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday", "Sunday"];

fn obj(v: Value) -> Doc {
    v.as_object().cloned().unwrap()
}

fn uid(doc: &Doc) -> Uuid {
    doc["id"].as_str().unwrap().parse().unwrap()
}

fn sid(doc: &Doc) -> String {
    doc["id"].as_str().unwrap().to_string()
}

/// A time a record holds, as an instant.
fn instant(v: &Value) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(v.as_str().expect("a time")).expect("RFC 3339").with_timezone(&Utc)
}

fn rfc(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// A wall-clock time on a local day in `tz`.
fn local(tz: Tz, day: NaiveDate, hhmm: &str) -> DateTime<Utc> {
    let (h, m) = hhmm.split_once(':').unwrap();
    tz.from_local_datetime(&day.and_hms_opt(h.parse().unwrap(), m.parse().unwrap(), 0).unwrap()).earliest().unwrap().with_timezone(&Utc)
}

/// The Mail app's `Communication` as far as Bookings uses it (the real app has no test seam in
/// this repository; its contract is its README and mail.yaml).
fn mail_stand_in() -> ferrum_meta::Package {
    let mut files = BTreeMap::new();
    files.insert("package.yaml".to_string(), "package: comms\nversion: 0.15.0\nlabel: Mail stand-in\ndepends: [core]\n".to_string());
    files.insert(
        "entities/mail.yaml".to_string(),
        r#"- name: Communication
  label: Communication
  kind: master
  title_field: subject
  fields:
    - {name: subject, type: data, max_length: 998}
    - {name: channel, type: select, options: [Email, SMS, Chat, Phone, Note, Meeting], default: Email, required: true}
    - {name: direction, type: select, options: [Sent, Received], default: Sent, required: true}
    - {name: recipients, type: text}
    - {name: content, type: text}
    - {name: reference_entity, type: data}
    - {name: reference_id, type: data}
    - {name: ics, type: text, read_only: true, hidden: true}
    - {name: seen, type: check}
- name: RecordMeeting
  label: Meeting of a Record
  kind: master
  title_field: title
  fields:
    - {name: title, type: data}
"#
        .to_string(),
    );
    ferrum_meta::catalog::load_package_files(&files).expect("mail stand-in")
}

async fn site_call(k: &Kernel, site: &Arc<dyn Site>, tenant: Uuid, method: &str, path: &str, body: Option<Value>, ip: &str) -> Result<SiteResponse, Error> {
    let (path, query) = path.split_once('?').unwrap_or((path, ""));
    let query: Map<String, Value> =
        query.split('&').filter(|p| !p.is_empty()).filter_map(|p| p.split_once('=')).map(|(k, v)| (k.to_string(), json!(v))).collect();
    let req = SiteRequest {
        tenant,
        user: None,
        method: method.into(),
        path: path.into(),
        query,
        headers: Map::new(),
        body: body.map(|b| b.to_string().into_bytes()).unwrap_or_default(),
        client_ip: ip.into(),
    };
    site.handle(k, req).await
}

struct T {
    k: Arc<Kernel>,
    tenant: Uuid,
    admin: Ctx,
    site: Arc<dyn Site>,
    calls: AtomicU32,
}

impl T {
    async fn insert(&self, ctx: &Ctx, entity: &str, v: Value) -> Doc {
        self.k.insert(ctx, entity, obj(v)).await.unwrap_or_else(|e| panic!("insert {entity}: {e:?}"))
    }
    async fn update(&self, ctx: &Ctx, entity: &str, id: Uuid, v: Value) -> Doc {
        self.k.update(ctx, entity, id, obj(v), None).await.unwrap_or_else(|e| panic!("update {entity}: {e:?}"))
    }
    async fn get(&self, entity: &str, id: Uuid) -> Doc {
        self.k.get(&self.admin, entity, id, false).await.unwrap_or_else(|e| panic!("get {entity}: {e:?}"))
    }
    async fn action(&self, ctx: &Ctx, entity: &str, id: Uuid, name: &str, params: Value) -> Result<Value, Error> {
        self.k.run_action(ctx, entity, id, name, params).await
    }
    async fn act(&self, ctx: &Ctx, entity: &str, id: Uuid, name: &str, params: Value) -> Value {
        self.action(ctx, entity, id, name, params).await.unwrap_or_else(|e| panic!("{entity}.{name}: {e:?}"))
    }
    async fn list(&self, ctx: &Ctx, entity: &str, filters: Value) -> Result<Vec<Doc>, Error> {
        let q = ListQuery { filters: ferrum_kernel::query::parse_filters(&filters).unwrap(), limit: Some(500), ..Default::default() };
        Ok(self.k.list(ctx, entity, &q).await?.rows)
    }
    async fn find_one(&self, entity: &str, filters: Value) -> Doc {
        let rows = self.list(&self.admin, entity, filters.clone()).await.unwrap();
        assert_eq!(rows.len(), 1, "{entity} {filters}");
        rows[0].clone()
    }
    /// A number from SQL with the tenant bound as $1 (and `id` as $2).
    async fn scalar(&self, sql: &str, id: Option<Uuid>) -> i64 {
        let mut tx = self.k.db.tenant_tx(self.tenant).await.unwrap();
        sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_string())).bind(self.tenant).bind(id).fetch_one(&mut *tx).await.unwrap()
    }
    async fn texts(&self, sql: &str, id: Option<Uuid>) -> Vec<String> {
        let mut tx = self.k.db.tenant_tx(self.tenant).await.unwrap();
        sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_string())).bind(self.tenant).bind(id).fetch_all(&mut *tx).await.unwrap()
    }
    /// A public request from its own address (the write throttle is per address).
    async fn site(&self, method: &str, path: &str, body: Option<Value>) -> Result<(u16, Value), Error> {
        let n = self.calls.fetch_add(1, Ordering::Relaxed);
        let r = site_call(&self.k, &self.site, self.tenant, method, path, body, &format!("10.9.{}.{}", n / 200, n % 200 + 1)).await?;
        assert_eq!(r.content_type, "application/json");
        assert!(r.headers.iter().any(|(k, v)| k == "cache-control" && v == "no-store"));
        Ok((r.status, serde_json::from_slice(&r.body).expect("json body")))
    }
    async fn get_pub(&self, path: &str) -> Value {
        self.site("GET", path, None).await.unwrap_or_else(|e| panic!("GET {path}: {e:?}")).1
    }
    async fn post_pub(&self, path: &str, body: Value) -> Result<Value, Error> {
        self.site("POST", path, Some(body)).await.map(|r| r.1)
    }
    async fn book(&self, body: Value) -> Result<Value, Error> {
        let (status, v) = self.site("POST", "/book", Some(body)).await?;
        assert_eq!(status, 201);
        Ok(v)
    }
    async fn raw(&self, path: &str) -> Result<SiteResponse, Error> {
        site_call(&self.k, &self.site, self.tenant, "GET", path, None, "10.8.0.1").await
    }
    async fn report(&self, ctx: &Ctx, name: &str, params: &[(&str, String)]) -> Value {
        let p: HashMap<String, String> = params.iter().map(|(k, v)| (k.to_string(), v.clone())).collect();
        ferrum_domain::reports::run(&self.k, ctx, name, &p).await.unwrap_or_else(|e| panic!("report {name}: {e:?}"))
    }
    async fn user(&self, email: &str, roles: &[&str]) -> Ctx {
        let roles: Vec<String> = roles.iter().map(|r| r.to_string()).collect();
        let id = self.k.create_user(&self.admin, email, email, Some("Correct-Horse-9"), &roles, false).await.expect("user");
        self.k.load_ctx(self.tenant, id, None, "it".into()).await.expect("ctx")
    }
    async fn reload(&self, ctx: &Ctx) -> Ctx {
        self.k.load_ctx(self.tenant, ctx.user, None, "it".into()).await.expect("ctx")
    }
    async fn maintain(&self, now: DateTime<Utc>) {
        ferrum_app_bookings::maintenance_at(&self.k, self.tenant, now).await.expect("maintenance");
    }
    async fn notes(&self, user: &Ctx) -> Vec<String> {
        self.texts("select title from notification where tenant_id = $1 and user_id = $2 order by created_at, id", Some(user.user)).await
    }
    async fn mails_to(&self, email: &str) -> Vec<Doc> {
        // A fresh context: the Mail app may have been installed after `admin` was loaded.
        let admin = self.reload(&self.admin).await;
        let mut rows = self.list(&admin, "Communication", json!({"recipients": email})).await.unwrap();
        rows.sort_by(|a, b| a["created_at"].as_str().cmp(&b["created_at"].as_str()));
        rows
    }
}

/// Start times (`HH:MM` in the query's zone) a staff member is offered.
fn times_for(slots: &Value, staff: &str) -> Vec<String> {
    slots["days"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|d| d["slots"].as_array().unwrap().iter())
        .filter(|s| s["staff"].as_array().unwrap().iter().any(|x| x["id"] == json!(staff)))
        .map(|s| s["time"].as_str().unwrap().to_string())
        .collect()
}

fn all_starts(slots: &Value) -> Vec<String> {
    slots["days"].as_array().unwrap().iter().flat_map(|d| d["slots"].as_array().unwrap().iter()).map(|s| s["start"].as_str().unwrap().to_string()).collect()
}

fn messages(e: &Error) -> String {
    match e {
        Error::Validation(list) => list.iter().map(|f| format!("{}: {}", f.field, f.message)).collect::<Vec<_>>().join(" | "),
        other => other.to_string(),
    }
}

/// A rendered mail with the template engine's escaped slashes (`&#x2f;`) written as slashes: what a mail reader shows.
fn shown(html: &str) -> String {
    html.replace("&#x2f;", "/")
}

/// What a hostile guest types as their name: a script, a quote and a link.
const HOSTILE: &str = r#"<script>alert(1)</script> "Q" <a href="https://evil.test/x">go</a>"#;

/// A mail body shows [`HOSTILE`] as text: every tag and quote escaped, nothing a mail reader runs or follows.
/// How many times it is shown.
fn shows_hostile_as_text(html: &str) -> usize {
    let html = shown(html);
    assert!(!html.contains("<script") && !html.contains("href=\"https://evil.test"), "{html}");
    let seen = html.matches("&lt;script&gt;alert(1)&lt;/script&gt; &quot;Q&quot; &lt;a href=&quot;https://evil.test/x&quot;&gt;go&lt;/a&gt;").count();
    assert!(seen > 0, "{html}");
    seen
}

fn token_in(content: &str) -> String {
    let at = content.find("token=").expect("a self-service link") + 6;
    content[at..at + 43].to_string()
}

/// The tests share one database that each of them resets: one at a time.
static DB: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn bookings_end_to_end() {
    let _db = DB.lock().unwrap_or_else(|e| e.into_inner());
    // Same runtime shape as the server: unoptimized async hook chains need more than 2 MiB.
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(scenario()).await.unwrap() });
}

async fn scenario() {
    let url = std::env::var("FERRUM_BOOKINGS_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://ferrum:ferrum@localhost:5432/ferrum_bookings_test".into());
    let db = Db::connect(DbConfig { url: url.clone(), max_connections: 24, ..Default::default() }).await.expect("connect");
    sqlx::raw_sql("drop schema if exists vault cascade; drop schema if exists public cascade; create schema public;").execute(&db.pool).await.expect("reset");
    ferrum_kernel::vault::open(&db, opener(&url), false).await.expect("the vault");
    let mut packages = ferrum_domain::packages().expect("platform packages");
    packages.extend(ferrum_app_erp::packages().expect("ERP's packages"));
    // Bookings without its Commerce connector, which deposits_end_to_end tests.
    packages.extend(
        ferrum_app_bookings::packages()
            .expect("app packages")
            .into_iter()
            .filter(|p| !["bookings_payments", "bookings_memberships", "bookings_forms"].contains(&p.name())),
    );
    packages.push(mail_stand_in());
    let catalog = Catalog::from_packages(packages).expect("catalog");
    let mut hooks = HookRegistry::default();
    ferrum_domain::register(&mut hooks);
    let erp_packages: Vec<String> = ferrum_app_erp::packages().unwrap().iter().map(|p| p.name().to_string()).collect();
    hooks.app("erp", &[], ferrum_app_erp::register);
    hooks.own("erp", &erp_packages);
    let bookings_packages: Vec<String> = ferrum_app_bookings::packages().unwrap().iter().map(|p| p.name().to_string()).collect();
    hooks.app("bookings", &bookings_packages, ferrum_app_bookings::register);
    hooks.own("bookings", &bookings_packages);
    set_report_sources();
    // Private addresses allowed: the outside calendar's stand-in is on this machine.
    let settings = KernelSettings { webhooks_allow_private: true, ..Default::default() };
    let k = Kernel::boot(db, catalog, hooks, settings, None).await.expect("boot");
    ferrum_domain::maintenance(&k).await.expect("partitions");
    let tenant = k
        .create_tenant(NewTenant {
            slug: "spa".into(),
            name: "Serenity Spa".into(),
            admin_email: "admin@spa.test".into(),
            admin_password: "Correct-Horse-9".into(),
            admin_name: None,
            packages: vec!["bookings".into()],
            settings: Some(json!({"fiscal_year_start_month": 4, "timezone": "Asia/Kolkata"})),
        })
        .await
        .expect("tenant");
    let session = k.login("spa", "admin@spa.test", "Correct-Horse-9").await.expect("login");
    let admin = k.load_ctx(tenant, session.user, Some(session.token_version), "it".into()).await.expect("ctx");
    let site = k.hooks.site("bookings").cloned().expect("bookings site");
    let t = T { k: k.clone(), tenant, admin, site, calls: AtomicU32::new(0) };
    let a = t.admin.clone();
    let ist: Tz = "Asia/Kolkata".parse().unwrap();
    let london: Tz = "Europe/London".parse().unwrap();
    let today = Utc::now().with_timezone(&ist).date_naive();
    let (d, d1, d2) = (today + Duration::days(3), today + Duration::days(4), today + Duration::days(5));
    let at = |day: NaiveDate, hhmm: &str| local(ist, day, hhmm);

    // ───────────── books, items, people ─────────────
    let inr = t.find_one("Currency", json!({"code": "INR"})).await;
    let company = t.insert(&a, "Company", json!({"company_name": "Serenity Spa", "abbr": "SS", "default_currency": inr["id"]})).await;
    let cid = uid(&company);
    let output_tax = uid(&t.find_one("Account", json!({"account_name": "Output Tax", "company": cid.to_string()})).await);
    t.insert(
        &a,
        "TaxTemplate",
        json!({"title": "GST 18%", "company": cid.to_string(), "kind": "Sales", "is_default": true,
               "rows": [{"charge_type": "On Net Total", "account": output_tax.to_string(), "description": "GST 18%", "rate": "18"}]}),
    )
    .await;
    let services_group = t.find_one("ItemGroup", json!({"group_name": "Services"})).await;
    let nos = t.find_one("Uom", json!({"uom_name": "Nos"})).await;
    let item = |code: &str| json!({"item_code": code, "item_name": code, "item_group": services_group["id"], "stock_uom": nos["id"], "is_stock_item": false});
    let massage_item = uid(&t.insert(&a, "Item", item("MASSAGE-60")).await);
    let yoga_item = uid(&t.insert(&a, "Item", item("YOGA-DROP-IN")).await);
    let manager = t.user("manager@spa.test", &["Bookings Manager"]).await;
    let asha_user = t.user("asha@spa.test", &["Bookings User"]).await;
    let ben_user = t.user("ben@spa.test", &["Bookings User"]).await;
    let clerk = t.user("clerk@spa.test", &["Sales User"]).await;

    // ───────────── setup: settings, staff, resources, services ─────────────
    assert!(matches!(t.site("GET", "/services", None).await, Err(Error::NotFound(_))), "no settings: the page is closed");
    let settings = t
        .insert(
            &manager,
            "BookingSettings",
            json!({"company": cid.to_string(), "public_page": true, "min_notice_minutes": 120, "max_advance_days": 60, "slot_interval_minutes": 30,
                   "cancellation_window_hours": 24, "reschedule_window_hours": 12, "public_url": "https://erp.spa.test/",
                   "manage_page_url": "https://spa.test/manage", "reminders": [{"minutes_before": 1440}, {"minutes_before": 60}]}),
        )
        .await;
    let settings_id = uid(&settings);
    assert_eq!(settings["signing_secret"], Value::Null, "the feed key is made on first use");
    let dup = t.k.update(&manager, "BookingSettings", settings_id, obj(json!({"reminders": [{"minutes_before": 60}, {"minutes_before": 60}]})), None).await;
    assert!(matches!(&dup, Err(Error::Validation(e)) if e[0].message.contains("already a reminder")), "{dup:?}");

    let every = |from: &str, to: &str| WEEK.iter().map(|d| json!({"weekday": d, "start_time": from, "end_time": to})).collect::<Vec<_>>();
    let mut asha_hours = every("09:00", "13:00");
    asha_hours.extend(every("14:00", "18:00"));
    let asha = t
        .insert(
            &manager,
            "BookingStaff",
            json!({"display_name": "Asha Rao", "email": "Asha@Spa.test", "time_zone": "Asia/Kolkata", "working_hours": asha_hours}),
        )
        .await;
    let ben = t
        .insert(
            &manager,
            "BookingStaff",
            json!({"display_name": "Ben Carter", "email": "ben@spa.test", "time_zone": "Europe/London", "working_hours": every("08:00", "16:00")}),
        )
        .await;
    let (asha_id, ben_id) = (uid(&asha), uid(&ben));
    assert_eq!(asha["email"], json!("asha@spa.test"));
    for (hours, tz, why) in [
        (json!([{"weekday": "Monday", "start_time": "9:00", "end_time": "17:00"}]), "Asia/Kolkata", "HH:MM"),
        (json!([{"weekday": "Monday", "start_time": "17:00", "end_time": "09:00"}]), "Asia/Kolkata", "after the start"),
        (
            json!([{"weekday": "Monday", "start_time": "09:00", "end_time": "13:00"}, {"weekday": "Monday", "start_time": "12:00", "end_time": "15:00"}]),
            "Asia/Kolkata",
            "overlaps",
        ),
        (json!([]), "Mars/Base", "IANA"),
    ] {
        let e =
            t.k.insert(&manager, "BookingStaff", obj(json!({"display_name": "X", "email": "x@spa.test", "time_zone": tz, "working_hours": hours})))
                .await
                .unwrap_err();
        assert!(messages(&e).contains(why), "{why}: {}", messages(&e));
    }
    let temp = t.insert(&manager, "BookingStaff", json!({"display_name": "Temp", "email": "temp@spa.test"})).await;
    assert_eq!(temp["time_zone"], json!("Asia/Kolkata"), "staff default to the workspace's zone");
    t.k.delete(&manager, "BookingStaff", uid(&temp), None).await.unwrap();
    assert!(matches!(t.k.insert(&asha_user, "BookingStaff", obj(json!({"display_name": "Me", "email": "me@spa.test"}))).await, Err(Error::Forbidden(_))));

    let room_a = uid(&t.insert(&manager, "BookingResource", json!({"resource_name": "Room A", "capacity": 1})).await);
    let room_b = uid(&t.insert(&manager, "BookingResource", json!({"resource_name": "Room B", "capacity": 1})).await);
    let studio = uid(&t.insert(&manager, "BookingResource", json!({"resource_name": "Studio", "capacity": 1})).await);

    let massage = t
        .insert(
            &manager,
            "BookingService",
            json!({"service_name": "Deep Tissue Massage", "duration_minutes": 60, "buffer_after_minutes": 15, "price": "1200",
                   "item": massage_item.to_string(), "location_type": "In Person", "location_details": "12 Lake Road, Pune",
                   "staff": [{"staff": sid(&asha)}, {"staff": sid(&ben)}], "resources": [{"resource": room_a.to_string()}, {"resource": room_b.to_string()}],
                   "questions": [{"question": "Any allergies?", "answer_type": "Yes/No", "required": true},
                                 {"question": "Pressure", "answer_type": "Choice", "options": "Soft\nMedium\nFirm"}]}),
        )
        .await;
    let yoga = t
        .insert(
            &manager,
            "BookingService",
            json!({"service_name": "Morning Yoga", "duration_minutes": 60, "capacity": 3, "price": "500", "item": yoga_item.to_string(),
                   "location_type": "Video", "location_details": "https://meet.spa.test/yoga", "staff": [{"staff": sid(&asha)}],
                   "resources": [{"resource": studio.to_string()}]}),
        )
        .await;
    let (massage_id, yoga_id) = (uid(&massage), uid(&yoga));
    for (body, why) in [
        (json!({"service_name": "Paid", "price": "10", "staff": [{"staff": sid(&asha)}]}), "Item is required"),
        (json!({"service_name": "Twice", "staff": [{"staff": sid(&asha)}, {"staff": sid(&asha)}]}), "listed twice"),
        (json!({"service_name": "Nobody"}), "add at least one row"),
        (json!({"service_name": "Choosy", "staff": [{"staff": sid(&asha)}], "questions": [{"question": "Q", "answer_type": "Choice"}]}), "Options is required"),
    ] {
        let e = t.k.insert(&manager, "BookingService", obj(body)).await.unwrap_err();
        assert!(messages(&e).contains(why), "{why}: {}", messages(&e));
    }
    assert!(matches!(t.k.insert(&asha_user, "BookingService", obj(json!({"service_name": "Mine"}))).await, Err(Error::Forbidden(_))));

    // ───────────── the public page: services and free slots ─────────────
    let listing = t.get_pub("/services").await;
    assert_eq!((listing["time_zone"].clone(), listing["currency"].clone()), (json!("Asia/Kolkata"), json!("INR")));
    let offered = listing["services"].as_array().unwrap();
    assert_eq!(offered.iter().map(|s| s["name"].as_str().unwrap()).collect::<Vec<_>>(), ["Deep Tissue Massage", "Morning Yoga"]);
    assert_eq!(offered[0]["price"], json!("1200"));
    assert_eq!(offered[0]["location"], json!("12 Lake Road, Pune"));
    assert_eq!(offered[0]["staff"].as_array().unwrap().iter().map(|s| s["name"].as_str().unwrap()).collect::<Vec<_>>(), ["Asha Rao", "Ben Carter"]);
    assert_eq!(offered[0]["questions"][0], json!({"question": "Any allergies?", "type": "Yes/No", "options": [], "required": true}));
    assert_eq!((offered[1]["seats"].clone(), offered[1]["location"].clone()), (json!(3), Value::Null), "video links go to booked guests only");

    let slots_path = |svc: Uuid, from: NaiveDate, to: NaiveDate, tz: &str| format!("/slots?service={svc}&from={from}&to={to}&time_zone={tz}");
    let day_slots = t.get_pub(&slots_path(massage_id, d, d, "Asia/Kolkata")).await;
    assert_eq!(day_slots["days"][0]["date"], json!(d.to_string()));
    let asha_day = ["09:00", "09:30", "10:00", "10:30", "11:00", "11:30", "12:00", "14:00", "14:30", "15:00", "15:30", "16:00", "16:30", "17:00"];
    assert_eq!(times_for(&day_slots, &sid(&asha)), asha_day, "the lunch break and closing time leave no room");
    let ben_opens = local(london, d, "08:00").with_timezone(&ist).format("%H:%M").to_string();
    assert_eq!(times_for(&day_slots, &sid(&ben)).first(), Some(&ben_opens), "Ben's 08:00 in London, shown in Pune time");
    // A New York guest sees the same instants in New York time.
    let ny_slots = t.get_pub(&slots_path(massage_id, d - Duration::days(1), d, "America/New_York")).await;
    let ny: Tz = "America/New_York".parse().unwrap();
    let first = at(d, "09:00");
    let seen =
        ny_slots["days"].as_array().unwrap().iter().flat_map(|x| x["slots"].as_array().unwrap().iter()).find(|s| s["start"] == json!(rfc(first))).unwrap();
    assert_eq!(seen["time"], json!(first.with_timezone(&ny).format("%H:%M").to_string()));
    // Minimum notice: nothing within two hours from now.
    let soonest = Utc::now() + Duration::minutes(120);
    for s in all_starts(&t.get_pub(&slots_path(massage_id, today, today + Duration::days(1), "Asia/Kolkata")).await) {
        assert!(DateTime::parse_from_rfc3339(&s).unwrap() >= soonest, "{s} is inside the notice period");
    }
    for bad in [slots_path(massage_id, d, d + Duration::days(62), "Asia/Kolkata"), slots_path(massage_id, d, d, "Mars/Base")] {
        assert!(matches!(t.site("GET", &bad, None).await, Err(Error::Validation(_))), "{bad}");
    }
    assert!(matches!(t.site("GET", &slots_path(Uuid::now_v7(), d, d, "UTC"), None).await, Err(Error::NotFound(_))));

    // Outside calendars: Comms' calendars through bookings_comms (S2-B2: busy_from_comms_hides_slots and the tests beside it).

    // ───────────── internal booking, buffers, fair choice of staff ─────────────
    let meera = t.insert(&manager, "Customer", json!({"customer_name": "Meera Iyer", "customer_type": "Individual", "email": "meera@example.test"})).await;
    let b1 = t
        .insert(
            &manager,
            "Booking",
            json!({"service": massage_id.to_string(), "staff": sid(&asha), "start_time": rfc(at(d, "10:00")), "customer": sid(&meera)}),
        )
        .await;
    assert_eq!(
        (b1["status"].clone(), b1["source"].clone(), b1["staff_name"].clone(), b1["resource"].clone(), b1["guest_name"].clone(), b1["guest_email"].clone()),
        (json!("Confirmed"), json!("Internal"), json!("Asha Rao"), json!(room_a.to_string()), json!("Meera Iyer"), json!("meera@example.test"))
    );
    assert_eq!((b1["end_time"].clone(), b1["block_end"].clone()), (json!(rfc(at(d, "11:00"))), json!(rfc(at(d, "11:15")))));
    assert_eq!((b1["rate"].clone(), b1["amount"].clone(), b1["company"].clone()), (json!("1200"), json!("1200"), json!(cid.to_string())));
    assert_eq!(b1["session_key"], b1["id"], "a one-to-one booking is its own session");
    assert!(b1["number"].as_str().unwrap().starts_with("BKG-"));
    let morning: Vec<String> =
        times_for(&t.get_pub(&slots_path(massage_id, d, d, "Asia/Kolkata")).await, &sid(&asha)).into_iter().filter(|x| x.as_str() < "13:00").collect();
    assert_eq!(morning, ["11:30", "12:00"], "10:00 blocks until 11:15 with its clean-up buffer");

    let massage_body = |name: &str, start: DateTime<Utc>, staff: Option<&str>| {
        json!({"service": massage_id.to_string(), "start_time": rfc(start), "staff": staff, "name": name,
               "email": format!("{}@Example.test", name.split(' ').next().unwrap()), "time_zone": "America/New_York",
               "answers": {"Any allergies?": "no", "Pressure": "firm"}})
    };
    // Asha already has a booking that day, Ben none: "any staff" goes to Ben, in the first room.
    let jane = t.book(massage_body("Jane Doe", at(d, "15:00"), None)).await.unwrap();
    let jane_token = jane["token"].as_str().unwrap().to_string();
    assert_eq!(jane_token.len(), 43);
    assert_eq!((jane["booking"]["staff"]["name"].clone(), jane["booking"]["status"].clone()), (json!("Ben Carter"), json!("Confirmed")));
    assert!(jane["booking"]["when"].as_str().unwrap().ends_with("(America/New_York)"));
    assert_eq!(jane["booking"]["links"]["manage"], json!(format!("https://spa.test/manage?token={jane_token}")));
    assert_eq!(jane["booking"]["links"]["ics"], json!(format!("https://erp.spa.test/api/site/spa/bookings/manage/{jane_token}/booking.ics")));
    let jane_id = uid(&t.find_one("Booking", json!({"guest_email": "jane@example.test"})).await);
    let jane_doc = t.get("Booking", jane_id).await;
    assert_eq!((jane_doc["source"].clone(), jane_doc["resource"].clone()), (json!("Public"), json!(room_a.to_string())));
    let answers: Vec<(String, String)> =
        jane_doc["answers"].as_array().unwrap().iter().map(|r| (r["question"].as_str().unwrap().into(), r["answer"].as_str().unwrap().into())).collect();
    assert_eq!(answers, [("Any allergies?".to_string(), "No".to_string()), ("Pressure".into(), "Firm".into())]);
    let kim = t.book(massage_body("Kim Lee", at(d, "15:00"), None)).await.unwrap();
    let kim_token = kim["token"].as_str().unwrap().to_string();
    assert_eq!(kim["booking"]["staff"]["name"], json!("Asha Rao"));
    let kim_id = uid(&t.find_one("Booking", json!({"guest_email": "kim@example.test"})).await);
    assert_eq!(t.get("Booking", kim_id).await["resource"], json!(room_b.to_string()), "Room A is Ben's at 15:00");
    let full = t.book(massage_body("Late Comer", at(d, "15:00"), None)).await.unwrap_err();
    assert!(matches!(&full, Error::Conflict(m) if m.contains("no staff member is available")), "{full:?}");

    // ───────────── what guests may not do ─────────────
    let bookings_now = t.scalar("select count(*) from e_booking where tenant_id = $1 and $2::uuid is null", None).await;
    let bot = t.book(json!({"service": massage_id.to_string(), "start_time": rfc(at(d, "16:00")), "name": "Bot", "email": "bot@example.test", "website": "http://spam.test"})).await.unwrap();
    assert_eq!(bot, json!({"status": "received"}), "the honeypot answers like a success");
    assert_eq!(t.scalar("select count(*) from e_booking where tenant_id = $1 and $2::uuid is null", None).await, bookings_now, "and books nothing");
    let refusals = [
        (json!({"service": massage_id.to_string(), "start_time": rfc(at(d, "16:00"))}), "name: is required | email: is required"),
        (
            json!({"service": massage_id.to_string(), "start_time": rfc(at(d, "16:00")), "name": "N", "email": "n@example.test"}),
            "Any allergies?: an answer is required",
        ),
        (
            json!({"service": massage_id.to_string(), "start_time": rfc(at(d, "16:00")), "name": "N", "email": "n@example.test", "answers": {"Any allergies?": "maybe"}}),
            "answer Yes or No",
        ),
        (
            json!({"service": massage_id.to_string(), "start_time": rfc(at(d, "16:10")), "staff": sid(&asha), "name": "N", "email": "n@example.test", "answers": {"Any allergies?": "no"}}),
            "not one of the offered start times",
        ),
        (
            json!({"service": massage_id.to_string(), "start_time": rfc(Utc::now() + Duration::minutes(30)), "name": "N", "email": "n@example.test", "answers": {"Any allergies?": "no"}}),
            "minimum notice",
        ),
        (
            json!({"service": massage_id.to_string(), "start_time": rfc(at(today + Duration::days(70), "10:00")), "name": "N", "email": "n@example.test", "answers": {"Any allergies?": "no"}}),
            "too far ahead",
        ),
        (
            json!({"service": massage_id.to_string(), "start_time": rfc(at(d, "13:00")), "staff": sid(&asha), "name": "N", "email": "n@example.test", "answers": {"Any allergies?": "no"}}),
            "outside working hours",
        ),
        (
            json!({"service": massage_id.to_string(), "start_time": rfc(at(d, "16:00")), "name": "N", "email": "n@example.test", "time_zone": "Mars/Base"}),
            "IANA",
        ),
        (
            json!({"service": massage_id.to_string(), "start_time": rfc(at(d, "16:00")), "seats": 2, "name": "N", "email": "n@example.test", "answers": {"Any allergies?": "no"}}),
            "1 seat(s)",
        ),
        (
            json!({"service": yoga_id.to_string(), "start_time": rfc(at(d1, "09:00")), "staff": sid(&ben), "name": "N", "email": "n@example.test"}),
            "does not provide Morning Yoga",
        ),
        (
            json!({"service": massage_id.to_string(), "start_time": rfc(at(d, "16:00")), "name": "N", "email": "not-an-email", "answers": {"Any allergies?": "no"}}),
            "valid email",
        ),
    ];
    for (body, why) in refusals {
        let e = t.book(body).await.unwrap_err();
        assert!(messages(&e).contains(why), "{why}: {}", messages(&e));
    }
    assert!(matches!(
        t.book(json!({"service": Uuid::now_v7().to_string(), "start_time": rfc(at(d, "16:00")), "name": "N", "email": "n@example.test"})).await,
        Err(Error::NotFound(_))
    ));

    // ───────────── racing for the same time ─────────────
    let race = |n: usize, staff: Option<String>, start: DateTime<Utc>, service: Uuid, prefix: &'static str| {
        let handles: Vec<_> = (0..n)
            .map(|i| {
                let (k, site) = (t.k.clone(), t.site.clone());
                let body = json!({"service": service.to_string(), "start_time": rfc(start), "staff": staff, "name": format!("{prefix} {i}"),
                                  "email": format!("{prefix}{i}@example.test"), "answers": if service == massage_id { json!({"Any allergies?": "No"}) } else { json!({}) }});
                tokio::spawn(async move { site_call(&k, &site, tenant, "POST", "/book", Some(body), &format!("198.51.100.{i}")).await })
            })
            .collect();
        async move {
            let mut out = Vec::new();
            for h in handles {
                out.push(h.await.unwrap());
            }
            out
        }
    };
    let results = race(6, Some(sid(&asha)), at(d, "16:30"), massage_id, "racer").await;
    assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1, "exactly one of six gets Asha at 16:30");
    assert!(results.iter().filter_map(|r| r.as_ref().err()).all(|e| matches!(e, Error::Conflict(_))), "the others are told the time is taken");
    let any_race = race(4, None, at(d1, "15:00"), massage_id, "anyrace").await;
    let winners: Vec<Value> = any_race.iter().filter_map(|r| r.as_ref().ok()).map(|r| serde_json::from_slice::<Value>(&r.body).unwrap()).collect();
    assert_eq!(winners.len(), 2, "two staff, two rooms: two of four");
    let mut winning_staff: Vec<String> = winners.iter().map(|w| w["booking"]["staff"]["name"].as_str().unwrap().to_string()).collect();
    winning_staff.sort();
    assert_eq!(winning_staff, ["Asha Rao", "Ben Carter"]);
    let ben_racer = winners.iter().find(|w| w["booking"]["staff"]["name"] == json!("Ben Carter")).unwrap();
    let ben_racer_id = uid(&t.find_one("Booking", json!({"guest_email": ben_racer["booking"]["guest"]["email"]})).await);

    // The database refuses an overlapping row for the same staff member by itself...
    let mut tx = t.k.db.tenant_tx(tenant).await.unwrap();
    let copy = |key: &str, shift: &str| {
        format!(
            "insert into e_booking (tenant_id, id, service, staff, status, start_time, end_time, block_start, block_end, session_key, seats) \
             select tenant_id, $2, service, staff, 'Confirmed', start_time + interval '{shift}', end_time + interval '{shift}', block_start + interval '{shift}', \
             block_end + interval '{shift}', {key}, 1 from e_booking where tenant_id = $1 and id = $3"
        )
    };
    let clash = sqlx::query(sqlx::AssertSqlSafe(copy("'intruder'", "30 minutes"))).bind(tenant).bind(Uuid::now_v7()).bind(uid(&b1)).execute(&mut *tx).await;
    assert_eq!(clash.unwrap_err().as_database_error().and_then(|e| e.code()).as_deref(), Some("23P01"), "exclusion constraint");
    tx.rollback().await.unwrap();
    let mut tx = t.k.db.tenant_tx(tenant).await.unwrap();
    let unscheduled =
        sqlx::query("insert into e_booking (tenant_id, id, status) values ($1, $2, 'Confirmed')").bind(tenant).bind(Uuid::now_v7()).execute(&mut *tx).await;
    assert_eq!(unscheduled.unwrap_err().as_database_error().and_then(|e| e.code()).as_deref(), Some("23514"), "an active booking without a schedule");
    tx.rollback().await.unwrap();

    // ───────────── guests manage their bookings ─────────────
    let view = t.get_pub(&format!("/manage/{kim_token}")).await;
    assert_eq!(
        (view["booking"]["status"].clone(), view["booking"]["can_cancel"].clone(), view["booking"]["can_reschedule"].clone()),
        (json!("Confirmed"), json!(true), json!(true))
    );
    assert_eq!(view["booking"]["location"], json!("12 Lake Road, Pune"));
    assert_eq!(view["booking"]["cancel_until"], json!(rfc(at(d, "15:00") - Duration::hours(24))));
    for bad in ["/manage/not-a-token", &format!("/manage/{}", "A".repeat(43))] {
        assert!(matches!(t.site("GET", bad, None).await, Err(Error::NotFound(_))), "{bad}");
    }
    let own = t.get_pub(&format!("/manage/{kim_token}/slots?from={d}&to={d}&time_zone=Asia/Kolkata")).await;
    assert!(times_for(&own, &sid(&asha)).contains(&"15:00".to_string()), "the booking's own time does not block a move");
    let busy = t.post_pub(&format!("/manage/{kim_token}/reschedule"), json!({"start_time": rfc(at(d, "10:00"))})).await.unwrap_err();
    assert!(matches!(busy, Error::Conflict(_)), "{busy:?}");
    let to_ben = t.post_pub(&format!("/manage/{kim_token}/reschedule"), json!({"start_time": rfc(at(d, "15:00")), "staff": sid(&ben)})).await.unwrap_err();
    assert!(matches!(to_ben, Error::Conflict(_)), "Ben has Jane at 15:00: {to_ben:?}");
    let moved = t.post_pub(&format!("/manage/{kim_token}/reschedule"), json!({"start_time": rfc(at(d, "11:30"))})).await.unwrap();
    assert_eq!((moved["booking"]["start_time"].clone(), moved["booking"]["staff"]["name"].clone()), (json!(rfc(at(d, "11:30"))), json!("Asha Rao")));
    let kim_doc = t.get("Booking", kim_id).await;
    assert_eq!(
        (kim_doc["resource"].clone(), kim_doc["last_change"].clone(), kim_doc["notice_version"].clone()),
        (json!(room_a.to_string()), json!("Rescheduled"), json!(2))
    );
    assert!(times_for(&t.get_pub(&slots_path(massage_id, d, d, "Asia/Kolkata")).await, &sid(&asha)).contains(&"15:00".to_string()), "15:00 is free again");
    // Windows: guests cannot cancel or move inside them.
    t.update(&manager, "BookingSettings", settings_id, json!({"cancellation_window_hours": 8760, "reschedule_window_hours": 8760})).await;
    let late = t.post_pub(&format!("/manage/{jane_token}/cancel"), json!({})).await.unwrap_err();
    assert!(messages(&late).contains("can no longer be cancelled online"), "{late:?}");
    let late = t.post_pub(&format!("/manage/{jane_token}/reschedule"), json!({"start_time": rfc(at(d, "15:30"))})).await.unwrap_err();
    assert!(messages(&late).contains("can no longer be rescheduled online"), "{late:?}");
    t.update(&manager, "BookingSettings", settings_id, json!({"cancellation_window_hours": 24, "reschedule_window_hours": 12})).await;
    let cancelled = t.post_pub(&format!("/manage/{kim_token}/cancel"), json!({"reason": "Flight changed"})).await.unwrap();
    assert_eq!(
        (cancelled["booking"]["status"].clone(), cancelled["booking"]["can_cancel"].clone(), cancelled["booking"]["location"].clone()),
        (json!("Cancelled"), json!(false), Value::Null)
    );
    assert_eq!(t.get("Booking", kim_id).await["cancellation_reason"], json!("Flight changed"));
    assert!(messages(&t.post_pub(&format!("/manage/{kim_token}/cancel"), json!({})).await.unwrap_err()).contains("already Cancelled"));
    assert!(
        messages(&t.post_pub(&format!("/manage/{kim_token}/reschedule"), json!({"start_time": rfc(at(d, "15:00"))})).await.unwrap_err())
            .contains("only pending or confirmed")
    );

    // ───────────── a class: shared seats, a waitlist, promotion ─────────────
    let class = |name: &str, seats: i64, waitlist: bool, day: NaiveDate| json!({"service": yoga_id.to_string(), "start_time": rfc(at(day, "09:00")), "seats": seats, "name": name, "email": format!("{}@example.test", name.to_lowercase()), "waitlist": waitlist});
    let ana = t.book(class("Ana", 2, false, d1)).await.unwrap();
    let ana_token = ana["booking"].clone();
    assert_eq!(
        (ana_token["status"].clone(), ana_token["seats"].clone(), ana_token["location"].clone()),
        (json!("Confirmed"), json!(2), json!("https://meet.spa.test/yoga"))
    );
    let ana_tok = ana["token"].as_str().unwrap().to_string();
    let yoga_slots = t.get_pub(&slots_path(yoga_id, d1, d1, "Asia/Kolkata")).await;
    let nine = yoga_slots["days"][0]["slots"].as_array().unwrap().iter().find(|s| s["time"] == json!("09:00")).cloned().unwrap();
    assert_eq!(nine["seats_left"], json!(1));
    let bo = t.book(class("Bo", 1, false, d1)).await.unwrap();
    let (ana_doc, bo_doc) =
        (t.find_one("Booking", json!({"guest_email": "ana@example.test"})).await, t.find_one("Booking", json!({"guest_email": "bo@example.test"})).await);
    assert_eq!(ana_doc["session_key"], bo_doc["session_key"], "Bo joined Ana's session");
    assert_ne!(ana_doc["session_key"], ana_doc["id"]);
    assert_eq!(bo["booking"]["status"], json!("Confirmed"));
    let no_room = t.book(class("Cy", 1, false, d1)).await.unwrap_err();
    assert!(matches!(&no_room, Error::Conflict(m) if m.contains("the class is full") && m.contains("waitlist")), "{no_room:?}");
    let cy = t.book(class("Cy", 1, true, d1)).await.unwrap();
    assert_eq!(
        (cy["booking"]["status"].clone(), cy["booking"]["waitlist_position"].clone(), cy["booking"]["can_cancel"].clone()),
        (json!("Waitlisted"), json!(1), json!(true))
    );
    let di = t.book(class("Di", 2, true, d1)).await.unwrap();
    assert_eq!(di["booking"]["waitlist_position"], json!(2));
    // A full class is not offered as a time; asked for with waitlist=1 it is listed, marked full, so a page can offer its waitlist.
    assert!(
        !times_for(&t.get_pub(&slots_path(yoga_id, d1, d1, "Asia/Kolkata")).await, &sid(&asha)).contains(&"09:00".to_string()),
        "a full class is not offered"
    );
    let listed = t.get_pub(&format!("{}&waitlist=1", slots_path(yoga_id, d1, d1, "Asia/Kolkata"))).await;
    let nine = listed["days"][0]["slots"].as_array().unwrap().iter().find(|s| s["time"] == json!("09:00")).cloned().expect("the full class is listed");
    assert_eq!((nine["full"].clone(), nine["seats_left"].clone(), nine["staff"][0]["id"].clone()), (json!(true), json!(0), json!(sid(&asha))));
    let open = |v: &Value| v["days"].as_array().unwrap().iter().flat_map(|d| d["slots"].as_array().unwrap().iter()).any(|s| s["time"] == json!("09:00"));
    assert!(
        !open(&t.act(&manager, "BookingService", yoga_id, "find_slots", json!({"from": d1.to_string(), "to": d1.to_string()})).await),
        "staff book a full class through its waitlist, not as an open time"
    );
    // Ana leaves: Cy's one seat fits at once; Di's two do not yet.
    t.post_pub(&format!("/manage/{ana_tok}/cancel"), json!({})).await.unwrap();
    let cy_doc = t.find_one("Booking", json!({"guest_email": "cy@example.test"})).await;
    let di_doc = t.find_one("Booking", json!({"guest_email": "di@example.test"})).await;
    assert_eq!(
        (cy_doc["status"].clone(), cy_doc["last_change"].clone(), cy_doc["resource"].clone()),
        (json!("Confirmed"), json!("Promoted"), json!(studio.to_string()))
    );
    assert_eq!(di_doc["status"], json!("Waitlisted"));
    assert_eq!(t.get_pub(&format!("/manage/{}", di["token"].as_str().unwrap())).await["booking"]["waitlist_position"], json!(1));
    // Five guests race for the three seats of a fresh session: three get in.
    let seats_race = race(5, None, at(d2, "09:00"), yoga_id, "yogi").await;
    assert_eq!(seats_race.iter().filter(|r| r.is_ok()).count(), 3, "seats are counted under the staff lock");
    assert!(seats_race.iter().filter_map(|r| r.as_ref().err()).all(|e| matches!(e, Error::Conflict(m) if m.contains("full"))));

    // ───────────── notices and the in-app fallback (no Mail app yet) ─────────────
    t.update(&manager, "BookingService", yoga_id, json!({"capacity": 4})).await;
    t.maintain(Utc::now()).await;
    assert_eq!(
        t.find_one("Booking", json!({"guest_email": "di@example.test"})).await["status"],
        json!("Confirmed"),
        "the larger class seats Di in maintenance"
    );
    let ben_notes = t.notes(&ben_user).await;
    assert_eq!(ben_notes.len(), 2, "{ben_notes:?}");
    assert_eq!(ben_notes[0], "New booking: Deep Tissue Massage with Jane Doe");
    let asha_notes = t.notes(&asha_user).await;
    assert!(asha_notes.contains(&"New booking: Deep Tissue Massage with Meera Iyer".to_string()), "{asha_notes:?}");
    assert!(!asha_notes.iter().any(|n| n.contains("Kim Lee")), "made, moved and cancelled before anyone was told: nothing to say");
    assert!(!asha_notes.iter().any(|n| n.contains("Ana")), "{asha_notes:?}");
    let pending_notices = "select count(*) from e_booking where tenant_id = $1 and notice_version > notified_version and $2::uuid is null";
    assert_eq!(t.scalar(pending_notices, None).await, 1, "only Di's promotion, made after this round's notices");
    t.maintain(Utc::now()).await;
    assert_eq!(t.scalar(pending_notices, None).await, 0);
    assert!(t.notes(&asha_user).await.contains(&"Waitlist seat filled: Morning Yoga with Di".to_string()));
    let (claims, notes) = (
        t.scalar("select count(*) from bookings_notice where tenant_id = $1 and $2::uuid is null", None).await,
        t.scalar("select count(*) from notification where tenant_id = $1 and $2::uuid is null", None).await,
    );
    t.maintain(Utc::now()).await;
    assert_eq!(t.scalar("select count(*) from bookings_notice where tenant_id = $1 and $2::uuid is null", None).await, claims, "nothing is sent twice");
    assert_eq!(t.scalar("select count(*) from notification where tenant_id = $1 and $2::uuid is null", None).await, notes);
    assert_eq!(
        t.scalar("select count(*) from bookings_notice where tenant_id = $1 and channel = 'email' and $2::uuid is null", None).await,
        0,
        "no Mail app, no email"
    );
    // The fallback for guests: a link staff can copy.
    let link = t.act(&manager, "Booking", uid(&b1), "guest_link", json!({})).await;
    assert!(link["url"].as_str().unwrap().starts_with("https://spa.test/manage?token="));
    assert_eq!(t.get_pub(&format!("/manage/{}", link["token"].as_str().unwrap())).await["booking"]["guest"]["name"], json!("Meera Iyer"));
    // With neither address in the settings, a server behind a link host gives the guest links through it: the booking
    // page through `s` (only the workspace's main host serves a page of the interface), its endpoints through `p`.
    t.update(&manager, "BookingSettings", settings_id, json!({"public_url": null, "manage_page_url": null})).await;
    let relative = t.act(&manager, "Booking", uid(&b1), "guest_link", json!({})).await;
    assert!(relative["url"].as_str().unwrap().starts_with("/bookings/book/spa/manage/"), "no address here, as before: {relative}");
    let linked = {
        let url = std::env::var("FERRUM_BOOKINGS_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://ferrum:ferrum@localhost:5432/ferrum_bookings_test".into());
        let db = Db::connect(DbConfig { url: url.clone(), max_connections: 4, ..Default::default() }).await.expect("connect");
        ferrum_kernel::vault::open(&db, opener(&url), false).await.expect("the vault");
        let mut packages = ferrum_domain::packages().expect("platform packages");
        packages.extend(ferrum_app_erp::packages().expect("ERP's packages"));
        packages.extend(
            ferrum_app_bookings::packages()
                .expect("app packages")
                .into_iter()
                .filter(|p| !["bookings_payments", "bookings_memberships", "bookings_forms"].contains(&p.name())),
        );
        packages.push(mail_stand_in());
        let mut hooks = HookRegistry::default();
        ferrum_domain::register(&mut hooks);
        let erp_packages: Vec<String> = ferrum_app_erp::packages().unwrap().iter().map(|p| p.name().to_string()).collect();
        hooks.app("erp", &[], ferrum_app_erp::register);
        hooks.own("erp", &erp_packages);
        let bookings_packages: Vec<String> = ferrum_app_bookings::packages().unwrap().iter().map(|p| p.name().to_string()).collect();
        hooks.app("bookings", &bookings_packages, ferrum_app_bookings::register);
        hooks.own("bookings", &bookings_packages);
        let named = KernelSettings { public_url: Some("https://erp.spa.test".into()), link_host: Some("go.spa.test".into()), ..Default::default() };
        Kernel::boot(db, Catalog::from_packages(packages).expect("catalog"), hooks, named, None).await.expect("boot")
    };
    let link = linked.run_action(&manager, "Booking", uid(&b1), "guest_link", json!({})).await.expect("a link");
    let token = link["token"].as_str().unwrap();
    assert_eq!(link["url"], json!(format!("https://go.spa.test/go/spa/s/bookings/book/spa/manage/{token}")));
    assert_eq!(link["api"], json!(format!("https://go.spa.test/go/spa/p/api/site/spa/bookings/manage/{token}")));
    t.update(&manager, "BookingSettings", settings_id, json!({"public_url": "https://erp.spa.test/", "manage_page_url": "https://spa.test/manage"})).await;

    // ───────────── with the Mail app: emails with invitations, approval ─────────────
    t.k.install_packages(tenant, &["comms".to_string(), "bookings_comms".to_string()]).await.expect("install mail");
    let manager = t.reload(&manager).await;
    let asha_user = t.reload(&asha_user).await;
    t.update(&manager, "BookingSettings", settings_id, json!({"approval_required": true})).await;
    let liam = t
        .book(
            json!({"service": massage_id.to_string(), "start_time": rfc(at(d, "12:00")), "staff": sid(&asha), "name": "Liam Park", "email": "liam@example.test",
                     "answers": {"Any allergies?": "No"}}),
        )
        .await
        .unwrap();
    assert_eq!(liam["booking"]["status"], json!("Pending"), "public bookings wait for staff");
    let liam_id = uid(&t.find_one("Booking", json!({"guest_email": "liam@example.test"})).await);
    t.maintain(Utc::now()).await;
    let mails = t.mails_to("liam@example.test").await;
    assert_eq!(mails.len(), 1);
    let when_noon = at(d, "12:00").with_timezone(&ist).format("%a %-d %b %Y, %H:%M").to_string();
    assert_eq!(mails[0]["subject"], json!(format!("Booking request received: Deep Tissue Massage, {when_noon} (Asia/Kolkata)")));
    assert_eq!((mails[0]["reference_entity"].clone(), mails[0]["reference_id"].clone()), (json!("Booking"), json!(liam_id.to_string())));
    assert_eq!(mails[0]["ics"], Value::Null, "no invitation before it is confirmed");
    assert!(t.notes(&asha_user).await.contains(&"To confirm: Deep Tissue Massage with Liam Park".to_string()));
    let emailed = token_in(mails[0]["content"].as_str().unwrap());
    assert_eq!(t.get_pub(&format!("/manage/{emailed}")).await["booking"]["status"], json!("Pending"), "the emailed link works");
    let asha_note_count = t.notes(&asha_user).await.len();
    t.act(&asha_user, "Booking", liam_id, "confirm", json!({})).await;
    t.maintain(Utc::now()).await;
    let mails = t.mails_to("liam@example.test").await;
    assert_eq!(mails.len(), 2);
    assert!(mails[1]["subject"].as_str().unwrap().starts_with("Booking confirmed: Deep Tissue Massage"));
    let invite = mails[1]["ics"].as_str().unwrap();
    assert!(
        invite.contains("METHOD:REQUEST") && invite.contains("SEQUENCE:2") && invite.contains("ORGANIZER;CN=\"Asha Rao\":mailto:asha@spa.test"),
        "{invite}"
    );
    assert!(invite.contains(&format!("DTSTART:{}", at(d, "12:00").format("%Y%m%dT%H%M%SZ"))));
    assert_eq!(t.notes(&asha_user).await.len(), asha_note_count, "Asha confirmed it herself: no note");
    let moved = t.act(&manager, "Booking", liam_id, "reschedule", json!({"start_time": rfc(at(d, "11:30"))})).await;
    assert_eq!(moved["start_time"], json!(rfc(at(d, "11:30"))));
    t.maintain(Utc::now()).await;
    let mails = t.mails_to("liam@example.test").await;
    assert_eq!(mails.len(), 3);
    assert!(mails[2]["subject"].as_str().unwrap().starts_with("Booking moved: Deep Tissue Massage"));
    assert!(mails[2]["ics"].as_str().unwrap().contains("SEQUENCE:3"));
    assert!(t.notes(&asha_user).await.contains(&"Booking moved: Deep Tissue Massage with Liam Park".to_string()));
    t.maintain(Utc::now()).await;
    assert_eq!(t.mails_to("liam@example.test").await.len(), 3, "each change is told once");
    t.update(&manager, "BookingSettings", settings_id, json!({"approval_required": false})).await;

    // ───────────── reminders: each once, stale ones skipped ─────────────
    let start = at(d, "11:30");
    t.maintain(start - Duration::minutes(1440) + Duration::minutes(1)).await;
    t.maintain(start - Duration::minutes(1440) + Duration::minutes(2)).await;
    let mails = t.mails_to("liam@example.test").await;
    assert_eq!(mails.len(), 4);
    assert!(mails[3]["subject"].as_str().unwrap().starts_with("Reminder: Deep Tissue Massage"));
    t.maintain(start - Duration::minutes(30)).await;
    t.maintain(start - Duration::minutes(10)).await;
    assert_eq!(t.mails_to("liam@example.test").await.len(), 5, "a day before and an hour before, once each");
    let reminder_claims = "select count(*) from bookings_notice where tenant_id = $1 and booking_id = $2 and kind = 'reminder' and channel = 'email'";
    assert_eq!(t.scalar(reminder_claims, Some(liam_id)).await, 2);
    // Maintenance down for a day: only the nearest reminder goes out, the stale one is skipped.
    t.maintain(at(d1, "14:40")).await;
    let ben_racer_mail = ben_racer["booking"]["guest"]["email"].as_str().unwrap().to_string();
    let racer_mails: Vec<String> = t.mails_to(&ben_racer_mail).await.iter().map(|m| m["subject"].as_str().unwrap().to_string()).collect();
    assert_eq!(racer_mails.iter().filter(|s| s.starts_with("Reminder:")).count(), 1, "{racer_mails:?}");
    assert_eq!(
        t.texts(
            "select key || '=' || channel from bookings_notice where tenant_id = $1 and booking_id = $2 and kind = 'reminder' order by key",
            Some(ben_racer_id)
        )
        .await,
        [format!("1440@{}=skipped", at(d1, "15:00").timestamp()), format!("60@{}=email", at(d1, "15:00").timestamp())]
    );

    // ───────────── staff: own bookings, time off, the rules on edits ─────────────
    let mine = t.list(&asha_user, "Booking", json!([])).await.unwrap();
    assert!(!mine.is_empty() && mine.iter().all(|b| b["staff_email"] == json!("asha@spa.test")), "Asha sees her own bookings only");
    assert!(matches!(t.k.get(&asha_user, "Booking", jane_id, false).await, Err(Error::NotFound(_))));
    assert!(matches!(t.action(&asha_user, "Booking", jane_id, "complete", json!({})).await, Err(Error::NotFound(_))));
    assert!(matches!(t.list(&clerk, "Booking", json!([])).await, Err(Error::Forbidden(_))));
    let moved_by_hand = t.k.update(&asha_user, "Booking", uid(&b1), obj(json!({"start_time": rfc(at(d, "14:00"))})), None).await.unwrap_err();
    assert!(messages(&moved_by_hand).contains("Reschedule action"), "{moved_by_hand:?}");
    t.update(&asha_user, "Booking", uid(&b1), json!({"notes": "Prefers lavender oil"})).await;
    assert!(messages(&t.k.delete(&manager, "Booking", uid(&b1), None).await.unwrap_err()).contains("cancel an active booking"));
    let off = t
        .insert(&asha_user, "StaffTimeOff", json!({"staff": sid(&asha), "from_time": rfc(at(d, "16:00")), "to_time": rfc(at(d, "17:00")), "reason": "Dentist"}))
        .await;
    assert_eq!((off["staff_name"].clone(), off["conflicting_bookings"].clone()), (json!("Asha Rao"), json!(1)), "the 16:30 racer is inside it");
    let theirs =
        t.k.insert(&asha_user, "StaffTimeOff", obj(json!({"staff": sid(&ben), "from_time": rfc(at(d, "16:00")), "to_time": rfc(at(d, "17:00"))}))).await;
    assert!(matches!(theirs, Err(Error::Forbidden(_))), "{theirs:?}");
    assert!(t.list(&ben_user, "StaffTimeOff", json!([])).await.unwrap().is_empty(), "Ben does not see Asha's time off");
    assert_eq!(times_for(&t.get_pub(&slots_path(massage_id, d, d, "Asia/Kolkata")).await, &sid(&asha)), ["14:00", "14:30", "15:00"]);
    let ben_free = t.act(&ben_user, "BookingService", massage_id, "find_slots", json!({"from": d.to_string(), "to": d.to_string(), "staff": sid(&ben)})).await;
    let ben_times = times_for(&ben_free, &sid(&ben));
    assert!(!ben_times.is_empty() && !ben_times.contains(&"15:00".to_string()), "find_slots for agents and staff: {ben_times:?}");
    // A booking being moved sees its own time as free: Ben's 15:00 is Jane's.
    let own = t
        .act(
            &ben_user,
            "BookingService",
            massage_id,
            "find_slots",
            json!({"from": d.to_string(), "to": d.to_string(), "staff": sid(&ben), "booking": jane_id.to_string()}),
        )
        .await;
    assert!(times_for(&own, &sid(&ben)).contains(&"15:00".to_string()), "find_slots with the booking being moved");
    assert!(
        messages(&t.action(&ben_user, "BookingService", massage_id, "find_slots", json!({"booking": "nobody"})).await.unwrap_err())
            .contains("is not a booking id")
    );

    // ───────────── completion, no-shows, invoices ─────────────
    let yesterday = today - Duration::days(1);
    let priya =
        t.insert(&manager, "Booking", json!({"service": massage_id.to_string(), "staff": sid(&asha), "start_time": rfc(at(yesterday, "10:00")), "guest_name": "Priya Shah", "guest_email": "priya@example.test"})).await;
    let noah = t
        .insert(
            &manager,
            "Booking",
            json!({"service": massage_id.to_string(), "staff": sid(&asha), "start_time": rfc(at(yesterday, "11:30")), "guest_name": "Noah Fox"}),
        )
        .await;
    let early = t.action(&manager, "Booking", jane_id, "complete", json!({})).await.unwrap_err();
    assert!(messages(&early).contains("once it has started"), "{early:?}");
    assert_eq!(t.act(&asha_user, "Booking", uid(&priya), "complete", json!({})).await["status"], json!("Completed"));
    assert_eq!(t.act(&manager, "Booking", uid(&noah), "mark_no_show", json!({})).await["status"], json!("No Show"));
    assert!(matches!(t.action(&asha_user, "Booking", uid(&priya), "make_sales_invoice", json!({})).await, Err(Error::Forbidden(_))), "staff do not invoice");
    let inv = t.act(&manager, "Booking", uid(&priya), "make_sales_invoice", json!({})).await;
    assert_eq!(inv["entity"], json!("SalesInvoice"));
    let inv_id: Uuid = inv["id"].as_str().unwrap().parse().unwrap();
    let invoice = t.get("SalesInvoice", inv_id).await;
    let customer = t.get("Customer", invoice["customer"].as_str().unwrap().parse().unwrap()).await;
    assert_eq!(
        (customer["customer_name"].clone(), customer["email"].clone()),
        (json!("Priya Shah"), json!("priya@example.test")),
        "the guest became a customer"
    );
    assert_eq!(t.get("Booking", uid(&priya)).await["customer"], customer["id"]);
    assert_eq!(
        (invoice["company"].clone(), invoice["items"][0]["qty"].clone(), invoice["items"][0]["rate"].clone(), invoice["net_total"].clone()),
        (json!(cid.to_string()), json!("1"), json!("1200"), json!("1200"))
    );
    assert_eq!(
        (invoice["total_taxes"].clone(), invoice["grand_total"].clone(), invoice["rounded_total"].clone()),
        (json!("216"), json!("1416"), json!("1416"))
    );
    let again = t.action(&manager, "Booking", uid(&priya), "make_sales_invoice", json!({})).await.unwrap_err();
    assert!(messages(&again).contains("already invoiced on a draft sales invoice"), "{again:?}");
    t.k.delete(&a, "SalesInvoice", inv_id, None).await.expect("drop the draft");
    assert_eq!(t.get("Booking", uid(&priya)).await["sales_invoice"], Value::Null, "deleting the draft frees the booking");
    let inv2: Uuid = t.act(&manager, "Booking", uid(&priya), "make_sales_invoice", json!({})).await["id"].as_str().unwrap().parse().unwrap();
    assert_eq!(t.get("SalesInvoice", inv2).await["customer"], customer["id"], "the same customer, found by email");
    let submitted = t.k.submit(&a, "SalesInvoice", inv2, None).await.expect("submit invoice");
    let again = t.action(&manager, "Booking", uid(&priya), "make_sales_invoice", json!({})).await.unwrap_err();
    assert!(messages(&again).contains(&format!("already invoiced on {}", submitted["number"].as_str().unwrap())), "{again:?}");
    t.k.cancel(&a, "SalesInvoice", inv2, None).await.expect("cancel invoice");
    let inv3: Uuid = t.act(&manager, "Booking", uid(&priya), "make_sales_invoice", json!({})).await["id"].as_str().unwrap().parse().unwrap();
    assert_ne!(inv3, inv2, "a cancelled invoice lets the booking be billed again");
    let di_id = uid(&t.find_one("Booking", json!({"guest_email": "di@example.test"})).await);
    let class_inv =
        t.get("SalesInvoice", t.act(&manager, "Booking", di_id, "make_sales_invoice", json!({})).await["id"].as_str().unwrap().parse().unwrap()).await;
    assert_eq!(
        (class_inv["items"][0]["qty"].clone(), class_inv["items"][0]["rate"].clone(), class_inv["net_total"].clone(), class_inv["grand_total"].clone()),
        (json!("2"), json!("500"), json!("1000"), json!("1180")),
        "two seats at the booked price"
    );
    let free = t.insert(&manager, "BookingService", json!({"service_name": "Consultation", "duration_minutes": 30, "staff": [{"staff": sid(&asha)}]})).await;
    let consult = t.insert(&manager, "Booking", json!({"service": sid(&free), "start_time": rfc(at(d2, "14:00")), "guest_name": "Omar"})).await;
    assert_eq!(consult["staff"], json!(sid(&asha)), "any staff: the only one");
    assert!(messages(&t.action(&manager, "Booking", uid(&consult), "make_sales_invoice", json!({})).await.unwrap_err()).contains("nothing to invoice"));
    let waiting = t
        .insert(
            &manager,
            "Booking",
            json!({"service": yoga_id.to_string(), "start_time": rfc(at(d2, "09:00")), "guest_name": "Wren", "seats": 2, "join_waitlist": true}),
        )
        .await;
    assert_eq!(waiting["status"], json!("Waitlisted"), "three of the four seats are taken: staff can queue a guest too");
    let ana_id = uid(&ana_doc);
    t.k.delete(&manager, "Booking", ana_id, None).await.expect("cancelled bookings may be deleted");
    let _ = ana_token;

    // ───────────── calendar feeds ─────────────
    let feed = t.act(&asha_user, "BookingStaff", asha_id, "calendar_feed", json!({})).await;
    let path = feed["path"].as_str().unwrap().to_string();
    assert!(feed["url"].as_str().unwrap().starts_with(&format!("https://erp.spa.test/api/site/spa/bookings/feeds/{asha_id}.ics?v=1&exp=")));
    assert_eq!(t.get("BookingSettings", settings_id).await["signing_secret"], json!(true), "the key now exists, write-only");
    let local_path = path.trim_start_matches("/api/site/spa/bookings").to_string();
    let cal = t.raw(&local_path).await.expect("feed");
    assert_eq!(cal.content_type, "text/calendar; charset=utf-8");
    let body = String::from_utf8(cal.body).unwrap().replace("\r\n ", "");
    assert!(body.contains("X-WR-CALNAME:Asha Rao — bookings"));
    assert!(body.contains("SUMMARY:Deep Tissue Massage: Meera Iyer"));
    assert!(body.contains("SUMMARY:Morning Yoga (4 booked)"), "one event per class session");
    assert!(!body.contains("Kim Lee") && !body.contains("Jane Doe"), "cancelled bookings and Ben's are not in Asha's feed");
    let tampered = local_path.replace("sig=", "sig=0");
    assert!(matches!(t.raw(&tampered).await, Err(Error::NotFound(_))));
    assert!(
        matches!(t.raw(&local_path.replace(&asha_id.to_string(), &ben_id.to_string())).await, Err(Error::NotFound(_))),
        "Asha's link opens nobody else's feed"
    );
    assert!(matches!(t.action(&ben_user, "BookingStaff", asha_id, "calendar_feed", json!({})).await, Err(Error::Forbidden(_))));
    let rotated = t.act(&asha_user, "BookingStaff", asha_id, "rotate_calendar_feed", json!({})).await;
    assert!(rotated["path"].as_str().unwrap().contains("?v=2&"));
    assert!(matches!(t.raw(&local_path).await, Err(Error::NotFound(_))), "the old link is retired");
    assert!(t.raw(rotated["path"].as_str().unwrap().trim_start_matches("/api/site/spa/bookings")).await.is_ok());
    let download = t.raw(&format!("/manage/{jane_token}/booking.ics")).await.expect("guest download");
    let ics = String::from_utf8(download.body).unwrap().replace("\r\n ", "");
    assert!(ics.contains("METHOD:PUBLISH") && ics.contains("SUMMARY:Deep Tissue Massage with Ben Carter") && ics.contains("STATUS:CONFIRMED"));
    assert!(download.headers.iter().any(|(k, v)| k == "content-disposition" && v.contains(".ics")));
    // Closing the page closes the guest endpoints; staff feeds keep working.
    t.update(&manager, "BookingSettings", settings_id, json!({"public_page": false})).await;
    assert!(matches!(t.site("GET", &format!("/manage/{jane_token}"), None).await, Err(Error::NotFound(_))));
    assert!(t.raw(rotated["path"].as_str().unwrap().trim_start_matches("/api/site/spa/bookings")).await.is_ok());

    // ───────────── reports ─────────────
    let day = [("from_date", d.to_string()), ("to_date", d.to_string())];
    let summary = t.report(&manager, "bookings_summary", &[day[0].clone(), day[1].clone(), ("group_by", "Status".into())]).await;
    let by_status: HashMap<String, Value> = summary["rows"].as_array().unwrap().iter().map(|r| (r["group"].as_str().unwrap().to_string(), r.clone())).collect();
    assert_eq!(
        (by_status["Confirmed"]["bookings"].clone(), by_status["Confirmed"]["seats"].clone(), by_status["Confirmed"]["amount"].clone()),
        (json!(4), json!(4), json!("4800"))
    );
    assert_eq!((by_status["Cancelled"]["bookings"].clone(), by_status["Cancelled"]["amount"].clone()), (json!(1), json!("0")));
    assert_eq!((summary["totals"]["bookings"].clone(), summary["totals"]["amount"].clone()), (json!(5), json!("4800")));
    let own = t.report(&asha_user, "bookings_summary", &[day[0].clone(), day[1].clone(), ("group_by", "Staff".into())]).await;
    assert_eq!(own["rows"].as_array().unwrap().iter().map(|r| r["group"].as_str().unwrap()).collect::<Vec<_>>(), ["Asha Rao"], "staff see their own numbers");
    assert_eq!(own["totals"]["bookings"], json!(4));
    let attendance = t.report(&manager, "bookings_attendance", &[day[0].clone(), day[1].clone(), ("group_by", "Staff".into())]).await;
    let asha_row = attendance["rows"].as_array().unwrap().iter().find(|r| r["group"] == json!("Asha Rao")).cloned().unwrap();
    assert_eq!((asha_row["bookings"].clone(), asha_row["cancelled"].clone(), asha_row["cancellation_rate"].clone()), (json!(4), json!(1), json!("25")));
    let past = t
        .report(&manager, "bookings_attendance", &[("from_date", yesterday.to_string()), ("to_date", yesterday.to_string()), ("group_by", "Service".into())])
        .await;
    assert_eq!(
        (past["totals"]["completed"].clone(), past["totals"]["no_show"].clone(), past["totals"]["no_show_rate"].clone()),
        (json!(1), json!(1), json!("50")),
        "one of the two who were due came"
    );
    let util = t.report(&manager, "bookings_staff_utilization", &day).await;
    let rows: HashMap<String, Value> = util["rows"].as_array().unwrap().iter().map(|r| (r["staff"].as_str().unwrap().to_string(), r.clone())).collect();
    assert_eq!(
        (rows["Asha Rao"]["available_minutes"].clone(), rows["Asha Rao"]["booked_minutes"].clone(), rows["Asha Rao"]["utilization"].clone()),
        (json!(420), json!(180), json!("42.86")),
        "eight hours less an hour off; Meera, Liam and the racer"
    );
    assert_eq!(
        (rows["Ben Carter"]["available_minutes"].clone(), rows["Ben Carter"]["booked_minutes"].clone(), rows["Ben Carter"]["utilization"].clone()),
        (json!(480), json!(60), json!("12.5"))
    );
    let own_util = t.report(&ben_user, "bookings_staff_utilization", &day).await;
    assert_eq!(own_util["rows"].as_array().unwrap().len(), 1);
    assert!(matches!(ferrum_domain::reports::run(&t.k, &clerk, "bookings_summary", &HashMap::new()).await, Err(Error::Forbidden(_))));

    // Staff edits follow their bookings (the email is what gives them access).
    t.update(&manager, "BookingStaff", ben_id, json!({"display_name": "Ben C.", "email": "ben.c@spa.test"})).await;
    let jane_now = t.get("Booking", jane_id).await;
    assert_eq!((jane_now["staff_name"].clone(), jane_now["staff_email"].clone()), (json!("Ben C."), json!("ben.c@spa.test")));

    // Guest links of long-past bookings are purged.
    let links = "select count(*) from bookings_token where tenant_id = $1 and booking_id = $2";
    assert!(t.scalar(links, Some(jane_id)).await >= 1);
    t.maintain(at(d, "16:00") + Duration::days(31)).await;
    assert_eq!(t.scalar(links, Some(jane_id)).await, 0);

    // ───────────── a series: the same local time each week, whatever the clocks do ─────────────
    let coaching = t
        .insert(
            &manager,
            "BookingService",
            json!({"service_name": "Coaching", "duration_minutes": 60, "location_type": "Video", "location_details": "https://meet.spa.test/c", "staff": [{"staff": ben_id.to_string()}]}),
        )
        .await;
    // The clocks go back in London on 27 October 2030, between the first date and the second.
    let on = |d: u32, m: u32| NaiveDate::from_ymd_opt(2030, m, d).unwrap();
    let session = |day: NaiveDate| json!({"service": sid(&coaching), "staff": ben_id.to_string(), "start_time": rfc(local(london, day, "10:00")), "guest_name": "Rae", "guest_email": "rae@spa.test"});
    let first = t.insert(&manager, "Booking", session(on(22, 10))).await;
    let first_id = uid(&first);
    let taken = t.insert(&manager, "Booking", session(on(29, 10))).await;
    let in_series = |series: &str| json!({"series": series});
    for bad in [json!({"every": "fortnightly", "count": 3}), json!({"every": "week", "count": 1}), json!({"every": "week", "count": 53}), json!({"count": 3})] {
        assert!(t.action(&manager, "Booking", first_id, "repeat", bad.clone()).await.is_err(), "{bad}");
    }
    // A series is whole or nothing: the week that is taken is named, and nothing was booked.
    let before = t.scalar("select count(*) from e_booking where tenant_id = $1 and guest_name = 'Rae'", None).await;
    let refused = t.action(&manager, "Booking", first_id, "repeat", json!({"every": "week", "count": 3})).await.unwrap_err();
    assert!(messages(&refused).contains("2030-10-29"), "{}", messages(&refused));
    assert_eq!(t.scalar("select count(*) from e_booking where tenant_id = $1 and guest_name = 'Rae'", None).await, before, "nothing was repeated");
    assert_eq!(t.get("Booking", first_id).await["series"], Value::Null);
    // Skipping what does not fit is the caller's choice, and the answer says what was skipped.
    // What the record page can give it asks for; what it cannot (a time, the free slots) is the
    // schedule's, and the page offers no button for it.
    let booking = manager.schema.entity("Booking").unwrap();
    let action = |name: &str| booking.def.actions.iter().find(|a| a.name == name).unwrap();
    for (name, asks) in [("repeat", &["every", "count", "skip_conflicts"][..]), ("cancel_booking", &["reason"]), ("cancel_series", &["reason"])] {
        assert_eq!(action(name).params.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), asks, "{name}");
    }
    assert!(action("reschedule").hidden && manager.schema.entity("BookingService").unwrap().def.actions.iter().any(|a| a.name == "find_slots" && a.hidden));
    // The page's dialog says "Yes".
    let out = t.act(&manager, "Booking", first_id, "repeat", json!({"every": "week", "count": 4, "skip_conflicts": "Yes"})).await;
    assert_eq!(out["skipped"].as_array().unwrap().len(), 1, "{out}");
    assert_eq!(out["skipped"][0]["date"], json!("2030-10-29"));
    assert_eq!(out["booked"].as_array().unwrap().len(), 2, "{out}");
    let series = out["series"].as_str().unwrap().to_string();
    let rows = t.list(&a, "Booking", in_series(&series)).await.unwrap();
    assert_eq!(rows.len(), 3, "the first and two more");
    let mut starts: Vec<DateTime<Utc>> = rows.iter().map(|r| r["start_time"].as_str().unwrap().parse().unwrap()).collect();
    starts.sort();
    assert_eq!(starts, vec![local(london, on(22, 10), "10:00"), local(london, on(5, 11), "10:00"), local(london, on(12, 11), "10:00")]);
    assert_eq!(starts[0].format("%H:%M").to_string(), "09:00", "10:00 in summer time");
    assert_eq!(starts[1].format("%H:%M").to_string(), "10:00", "and 10:00 in winter time: an hour later in UTC, the same on the wall");
    assert!(rows.iter().all(|r| r["status"] == json!("Confirmed") && r["staff"] == json!(ben_id.to_string())));
    assert!(t.action(&manager, "Booking", first_id, "repeat", json!({"every": "week", "count": 2})).await.is_err(), "a booking joins one series");
    // The engine still places each one: the slot of a later date is gone for anyone else.
    let clash = t.k.insert(&manager, "Booking", obj(session(on(12, 11)))).await;
    assert!(clash.is_err(), "{clash:?}");
    // Each stays its own booking, and a series can end from any point on.
    let middle = rows.iter().find(|r| r["start_time"].as_str().unwrap().parse::<DateTime<Utc>>().unwrap() == starts[1]).unwrap();
    let ended = t.act(&manager, "Booking", uid(middle), "cancel_series", json!({"reason": "Moved away"})).await;
    assert_eq!(ended["cancelled"].as_array().unwrap().len(), 2, "this one and the later one: {ended}");
    assert_eq!(t.get("Booking", first_id).await["status"], json!("Confirmed"), "the earlier one stays");
    assert_eq!(t.get("Booking", uid(middle)).await["cancellation_reason"], json!("Moved away"));
    assert!(t.action(&manager, "Booking", uid(&taken), "cancel_series", json!({})).await.is_err(), "not in a series");

    // ───────────── a guest books a series from the page, where the service lets them ─────────────
    t.update(&manager, "BookingSettings", settings_id, json!({"public_page": true})).await;
    let week = |n: i64| today + Duration::days(7 * n);
    let weekly = |name: &str, day: NaiveDate, count: i64| {
        json!({"service": sid(&coaching), "staff": ben_id.to_string(), "start_time": rfc(local(london, day, "11:30")), "name": name,
               "email": format!("{}@example.test", name.to_lowercase()), "time_zone": "Europe/London", "repeat_every": "week", "repeat_count": count})
    };
    let once = t.book(weekly("Sol", week(5), 3)).await.unwrap_err();
    assert!(messages(&once).contains("one at a time"), "{}", messages(&once));
    assert!(t.get_pub("/services").await["services"].as_array().unwrap().iter().all(|s| s["repeats"] == json!(0)), "nothing offers a series yet");
    t.update(&manager, "BookingService", uid(&coaching), json!({"guest_repeat_max": 3})).await;
    let page = t.get_pub("/services").await;
    let offered = page["services"].as_array().unwrap().iter().find(|s| s["id"] == json!(sid(&coaching))).unwrap().clone();
    assert_eq!(offered["repeats"], json!(3), "{page}");
    assert!(messages(&t.book(weekly("Sol", week(5), 4)).await.unwrap_err()).contains("at most 3"));
    assert!(messages(&t.book(weekly("Sol", week(5), 1)).await.unwrap_err()).contains("2 or more"));
    let booked = t.book(weekly("Sol", week(5), 3)).await.unwrap();
    assert_eq!(booked["later"].as_array().unwrap().len(), 2, "{booked}");
    let sol = t.list(&a, "Booking", json!({"guest_email": "sol@example.test"})).await.unwrap();
    assert_eq!(sol.len(), 3, "this one and two more weeks");
    assert!(sol.iter().all(|r| r["series"] == sol[0]["series"] && !r["series"].is_null() && r["status"] == json!("Confirmed")));
    assert!(sol.iter().all(|r| r["source"] == json!("Public")), "each date was booked from the page");
    let mut weeks: Vec<DateTime<Utc>> = sol.iter().map(|r| r["start_time"].as_str().unwrap().parse().unwrap()).collect();
    weeks.sort();
    assert_eq!(weeks, vec![local(london, week(5), "11:30"), local(london, week(6), "11:30"), local(london, week(7), "11:30")]);
    // Whole or nothing for a guest too: the week that is taken is named, and nothing was booked.
    let clash = t.book(weekly("Tam", week(4), 2)).await.unwrap_err();
    assert!(messages(&clash).contains(&week(5).to_string()), "{}", messages(&clash));
    assert_eq!(t.scalar("select count(*) from e_booking where tenant_id = $1 and guest_email = 'tam@example.test'", None).await, 0);
    t.update(&manager, "BookingSettings", settings_id, json!({"public_page": false})).await;

    // ───────────── someone leaves: no more bookings, and those made stay for a person to move ─────────────
    let leaver = t.user("leaver@spa.test", &["Bookings User"]).await;
    let leaving = t
        .insert(
            &manager,
            "BookingStaff",
            json!({"display_name": "Leaver", "email": "Leaver@spa.test", "time_zone": "Europe/London", "working_hours": every("08:00", "16:00")}),
        )
        .await;
    let session_with = |who: &Doc, day: NaiveDate| json!({"service": sid(&coaching), "staff": sid(who), "start_time": rfc(local(london, day, "11:00")), "guest_name": "Una", "guest_email": "una@spa.test"});
    t.update(&manager, "BookingService", uid(&coaching), json!({"staff": [{"staff": ben_id.to_string()}, {"staff": sid(&leaving)}]})).await;
    let kept = t.insert(&manager, "Booking", session_with(&leaving, on(5, 11))).await;
    t.k.deprovision_user(&a, leaver.user, None, "left").await.expect("deprovisioned");
    while t.k.dispatch_outbox_once().await.unwrap() > 0 {}
    assert_eq!(t.get("BookingStaff", uid(&leaving)).await["active"], json!(false), "their calendar closes");
    assert!(t.k.insert(&manager, "Booking", obj(session_with(&leaving, on(6, 11)))).await.is_err(), "no more bookings");
    assert_eq!(t.get("Booking", uid(&kept)).await["status"], json!("Confirmed"), "what a guest was promised stays, for a person to move");

    // A booked time that becomes busy elsewhere (FEO-032): busy_changed_marks_a_clash.
    t.update(&manager, "BookingSettings", settings_id, json!({"public_page": false})).await;

    // Writes are throttled per address and workspace, counted in the database for every replica.
    let cancel = |ip: &'static str| site_call(&t.k, &t.site, t.tenant, "POST", "/manage/no-such-link/cancel", Some(json!({})), ip);
    for _ in 0..30 {
        assert!(!matches!(cancel("10.7.0.1").await, Err(Error::TooManyRequests(_))));
    }
    assert!(matches!(cancel("10.7.0.1").await, Err(Error::TooManyRequests(_))), "the 31st write in ten minutes");
    assert!(!matches!(cancel("10.7.0.2").await, Err(Error::TooManyRequests(_))), "another address");
}

/// The workspace's receipts of operations: (caller, capability, key, actor), oldest first.
async fn receipts_of(t: &T) -> Vec<(Option<String>, String, String, Option<Uuid>)> {
    let mut tx = t.k.db.tenant_tx(t.tenant).await.unwrap();
    sqlx::query_as("select caller, capability, effect_key, actor from logic_effect order by created_at, effect_key").fetch_all(&mut *tx).await.unwrap()
}

/// A decimal as text without trailing zeros.
fn dec_of(v: &Value) -> String {
    let text = match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    text.parse::<rust_decimal::Decimal>().map(|d| d.normalize().to_string()).unwrap_or(text)
}

/// A fresh database with one workspace (zone Asia/Kolkata) on Bookings and the packages in `extra`
/// (`commerce` and `bookings_payments` for deposits, `comms` for the Mail stand-in).
/// The reports the server registers at start (replacing any set before, so every test sees the same ones alone or in any order).
fn set_report_sources() {
    let mut sources: Vec<_> = ferrum_app_erp::reports().into_iter().map(|s| ("erp".to_string(), s)).collect();
    sources.extend(ferrum_app_bookings::reports().into_iter().map(|s| ("bookings".to_string(), s)));
    ferrum_domain::reports::set_sources(sources).expect("report sources");
}

async fn boot(slug: &str, extra: &[&str]) -> T {
    boot_with(slug, extra, None).await
}

/// What the server's own mailer was asked to send.
#[derive(Default)]
struct Sent(std::sync::Mutex<Vec<(String, String, String)>>);

#[async_trait::async_trait]
impl ferrum_kernel::Mailer for Sent {
    async fn send(&self, to: &str, subject: &str, html: &str) -> Result<(), Error> {
        self.0.lock().unwrap().push((to.into(), subject.into(), html.into()));
        Ok(())
    }
}

/// [`boot`], with the server's mailer when given.
async fn boot_with(slug: &str, extra: &[&str], mailer: Option<Arc<dyn ferrum_kernel::Mailer>>) -> T {
    let url = std::env::var("FERRUM_BOOKINGS_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://ferrum:ferrum@localhost:5432/ferrum_bookings_test".into());
    let db = Db::connect(DbConfig { url: url.clone(), max_connections: 24, ..Default::default() }).await.expect("connect");
    sqlx::raw_sql("drop schema if exists vault cascade; drop schema if exists public cascade; create schema public;").execute(&db.pool).await.expect("reset");
    ferrum_kernel::vault::open(&db, opener(&url), false).await.expect("the vault");
    let commerce = extra.contains(&"commerce");
    let mut packages = ferrum_domain::packages().expect("platform packages");
    packages.extend(ferrum_app_erp::packages().expect("ERP's packages"));
    if commerce {
        packages.extend(
            ferrum_app_commerce::packages()
                .expect("Commerce's packages")
                .into_iter()
                .filter(|p| p.name() != "commerce_subscriptions" && (extra.contains(&"telecom") || p.name() != "commerce_telecom")),
        );
    }
    // Payments, for Booking Deposits.
    let payments = extra.contains(&"payments");
    if payments {
        packages.extend(ferrum_app_payments::packages().expect("Payments' packages"));
    }
    // Forms, for a completed booking's survey (its packages are added below).
    let forms = extra.contains(&"forms");
    // ERP's Finance, for Booking Memberships.
    let finance = extra.contains(&"finance");
    if finance {
        packages.extend(ferrum_finance::packages().expect("Finance's packages"));
    }
    let mut ours: Vec<_> = ferrum_app_bookings::packages()
        .expect("app packages")
        .into_iter()
        .filter(|p| (payments || p.name() != "bookings_payments") && (forms || p.name() != "bookings_forms") && (finance || p.name() != "bookings_memberships"))
        .collect();
    // A Booking Deposits that may not ask Payments for a payment: the gate answers that it is unavailable.
    if extra.contains(&"no_payment_use") {
        for p in ours.iter_mut().filter(|p| p.name() == "bookings_payments") {
            p.manifest.uses.retain(|u| u.capability != "payments.payment_intent.create");
        }
    }
    // A Booking Deposits that may not read Payments' records: they are read through the gate or not at all.
    if extra.contains(&"no_payment_read") {
        for p in ours.iter_mut().filter(|p| p.name() == "bookings_payments") {
            p.manifest.uses.retain(|u| !u.capability.ends_with(".read"));
        }
    }
    // Booking Memberships that may not ask Finance: the gate refuses the call as it does where Finance cannot answer.
    if extra.contains(&"finance_refused") {
        for p in ours.iter_mut().filter(|p| p.name() == "bookings_memberships") {
            p.manifest.uses.clear();
        }
    }
    packages.extend(ours);
    // "comms_app" is the real Mail, Chat and Calendar app (for the meetings it makes); otherwise the stand-in.
    let real_comms = extra.contains(&"comms_app");
    if real_comms {
        packages.extend(ferrum_app_comms::packages().expect("Comms' packages"));
    } else {
        packages.push(mail_stand_in());
    }
    if forms {
        packages.extend(ferrum_app_forms::packages().expect("Forms' packages"));
    }
    // The Telecom app, whose simulator serves the workspace's text channel.
    let telecom = extra.contains(&"telecom");
    if telecom {
        packages.extend(ferrum_app_telecom::packages().expect("Telecom's packages"));
    }
    let catalog = Catalog::from_packages(packages).expect("catalog");
    let mut hooks = HookRegistry::default();
    ferrum_domain::register(&mut hooks);
    let erp_packages: Vec<String> = ferrum_app_erp::packages().unwrap().iter().map(|p| p.name().to_string()).collect();
    hooks.app("erp", &[], ferrum_app_erp::register);
    hooks.own("erp", &erp_packages);
    if forms {
        hooks.app("forms", &[], ferrum_app_forms::register);
        let forms_packages: Vec<String> = ferrum_app_forms::packages().unwrap().iter().map(|p| p.name().to_string()).collect();
        hooks.own("forms", &forms_packages);
    }
    if payments {
        hooks.app("payments", &[], ferrum_app_payments::register);
        let payments_packages: Vec<String> = ferrum_app_payments::packages().unwrap().iter().map(|p| p.name().to_string()).collect();
        hooks.own("payments", &payments_packages);
    }
    if telecom {
        hooks.app("telecom", &[], ferrum_app_telecom::register);
        let telecom_packages: Vec<String> = ferrum_app_telecom::packages().unwrap().iter().map(|p| p.name().to_string()).collect();
        hooks.own("telecom", &telecom_packages);
    }
    if real_comms {
        hooks.app("comms", &[], |h| {
            ferrum_app_comms::register(h);
            *COMMS_VAULT.lock().unwrap_or_else(|e| e.into_inner()) = Some(h.vault());
        });
        let comms_packages: Vec<String> = ferrum_app_comms::packages().unwrap().iter().map(|p| p.name().to_string()).collect();
        hooks.own("comms", &comms_packages);
    }
    if finance {
        ferrum_finance::register(&mut hooks);
    }
    if commerce {
        hooks.app("commerce", &[], ferrum_app_commerce::register);
        let commerce_packages: Vec<String> = ferrum_app_commerce::packages().unwrap().iter().map(|p| p.name().to_string()).collect();
        hooks.own("commerce", &commerce_packages);
    }
    let bookings_packages: Vec<String> = ferrum_app_bookings::packages().unwrap().iter().map(|p| p.name().to_string()).collect();
    hooks.app("bookings", &bookings_packages, ferrum_app_bookings::register);
    hooks.own("bookings", &bookings_packages);
    set_report_sources();
    // Telecom's channel is called back at the server's own address: one on this machine, which a development server may call.
    let settings = if payments {
        // The payer's page is at the server's public address.
        KernelSettings { public_url: Some("https://ferrum.example.test".into()), ..Default::default() }
    } else if telecom {
        KernelSettings { public_url: Some("http://127.0.0.1:9".into()), webhooks_allow_private: true, ..Default::default() }
    } else {
        KernelSettings::default()
    };
    let k = Kernel::boot(db, catalog, hooks, settings, mailer).await.expect("boot");
    ferrum_domain::maintenance(&k).await.expect("partitions");
    let mut installed = vec!["bookings".to_string()];
    // Markers of the catalog, not packages.
    installed.extend(
        extra
            .iter()
            .filter(|p| !["finance_refused", "no_payment_use", "no_payment_read"].contains(*p))
            .map(|p| if *p == "comms_app" { "comms" } else { p }.to_string()),
    );
    let tenant = k
        .create_tenant(NewTenant {
            slug: slug.into(),
            name: slug.into(),
            admin_email: format!("admin@{slug}.test"),
            admin_password: "Correct-Horse-9".into(),
            admin_name: None,
            packages: installed,
            settings: Some(json!({"fiscal_year_start_month": 4, "timezone": "Asia/Kolkata"})),
        })
        .await
        .expect("tenant");
    let session = k.login(slug, &format!("admin@{slug}.test"), "Correct-Horse-9").await.expect("login");
    let admin = k.load_ctx(tenant, session.user, Some(session.token_version), "it".into()).await.expect("ctx");
    let site = k.hooks.site("bookings").cloned().expect("bookings site");
    T { k: k.clone(), tenant, admin, site, calls: AtomicU32::new(0) }
}

/// The handle the real Comms app was given at its last registration (`boot` with `comms_app`): what an operator's
/// secrets for it are set with.
static COMMS_VAULT: std::sync::Mutex<Option<ferrum_kernel::vault::Vault>> = std::sync::Mutex::new(None);

fn run(f: impl std::future::Future<Output = ()> + Send + 'static) {
    let _db = DB.lock().unwrap_or_else(|e| e.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(f).await.unwrap() });
}

/// The first `weekday` on or after `from`.
fn next(from: NaiveDate, weekday: chrono::Weekday) -> NaiveDate {
    use chrono::Datelike;
    from.iter_days().find(|d| d.weekday() == weekday).unwrap()
}

#[test]
fn working_calendars_end_to_end() {
    run(working_calendars());
}

/// A clinic's staff follow the workspace's "pune" calendar (weekdays 09:00-12:00): its holiday
/// closes a Monday for every service, a dated row opens a Saturday morning once, and a booking on a
/// day closed after it was made is kept and flagged.
async fn working_calendars() {
    let t = boot("clinic", &[]).await;
    let a = t.admin.clone();
    let ist: Tz = "Asia/Kolkata".parse().unwrap();
    let monday = next(Utc::now().with_timezone(&ist).date_naive() + Duration::days(3), chrono::Weekday::Mon);
    let (tuesday, saturday) = (monday + Duration::days(1), monday + Duration::days(5));
    {
        let mut tx = t.k.db.tenant_tx(t.tenant).await.unwrap();
        let hours = json!({"mon": [["09:00", "12:00"]], "tue": [["09:00", "12:00"]], "wed": [["09:00", "12:00"]], "thu": [["09:00", "12:00"]], "fri": [["09:00", "12:00"]]});
        sqlx::query("insert into logic_calendar (tenant_id, name, zone, weekends, holidays, hours) values ($1, 'pune', 'Asia/Kolkata', '{sat,sun}', $2, $3)")
            .bind(t.tenant)
            .bind(vec![monday])
            .bind(hours)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }
    let settings =
        uid(&t.insert(&a, "BookingSettings", json!({"public_page": true, "min_notice_minutes": 0, "max_advance_days": 60, "slot_interval_minutes": 60})).await);
    let e = t.k.insert(&a, "BookingStaff", obj(json!({"display_name": "X", "email": "x@clinic.test", "calendar": "nowhere"}))).await.unwrap_err();
    assert!(messages(&e).contains("working calendar"), "{}", messages(&e));
    let staff = t.insert(&a, "BookingStaff", json!({"display_name": "Dr Rao", "email": "rao@clinic.test", "calendar": "pune"})).await;
    let svc = uid(&t.insert(&a, "BookingService", json!({"service_name": "Checkup", "duration_minutes": 60, "staff": [{"staff": sid(&staff)}]})).await);
    let who = sid(&staff);
    let day = |d: NaiveDate| {
        let (t, who) = (&t, &who);
        async move { times_for(&t.get_pub(&format!("/slots?service={svc}&from={d}&to={d}&time_zone=Asia/Kolkata")).await, who) }
    };
    assert!(day(monday).await.is_empty(), "the calendar's holiday removes that day's slots");
    assert_eq!(day(tuesday).await, ["09:00", "10:00", "11:00"], "no working hours of their own: the calendar's");
    assert!(day(saturday).await.is_empty(), "weekend");
    let pune = |exceptions: Value| {
        let h = json!([["09:00", "12:00"]]);
        json!({"zone": "Asia/Kolkata", "weekends": ["sat", "sun"], "holidays": [monday.to_string()],
               "hours": {"mon": h, "tue": h, "wed": h, "thu": h, "fri": h}, "exceptions": exceptions})
    };
    let saturday_open = json!({saturday.to_string(): {"open": true, "hours": [["10:00", "12:00"]]}});
    t.k.put_logic_calendar(&a, "pune", &pune(saturday_open)).await.unwrap();
    assert_eq!(day(saturday).await, ["10:00", "11:00"], "a one-off open Saturday, as an exception of the calendar");

    // Booked on Tuesday; then the business closes that Tuesday: the booking stays, flagged.
    let b =
        t.book(json!({"service": svc.to_string(), "start_time": rfc(local(ist, tuesday, "10:00")), "name": "Guest", "email": "g@example.test"})).await.unwrap();
    let bid = uid(&t.find_one("Booking", json!({"number": b["booking"]["number"]})).await);
    t.maintain(Utc::now()).await;
    assert_eq!(t.get("Booking", bid).await["closed_clash"], json!(false));
    let both = json!({saturday.to_string(): {"open": true, "hours": [["10:00", "12:00"]]}, tuesday.to_string(): {"open": false}});
    t.k.put_logic_calendar(&a, "pune", &pune(both)).await.unwrap();
    assert!(day(tuesday).await.is_empty(), "a closure the calendar holds");
    t.maintain(Utc::now()).await;
    let kept = t.get("Booking", bid).await;
    assert_eq!((kept["status"].clone(), kept["closed_clash"].clone()), (json!("Confirmed"), json!(true)), "kept and flagged, not deleted");
    // A business calendar that does not exist is refused; one that does closes its holidays for everyone.
    let e = t.k.update(&a, "BookingSettings", settings, obj(json!({"calendar": "nowhere"})), None).await.unwrap_err();
    assert!(messages(&e).contains("working calendar"), "{}", messages(&e));
}

#[test]
fn calendar_exceptions_end_to_end() {
    run(calendar_exceptions());
}

/// Staff on a platform calendar (weekdays 09:00-12:00 and 14:00-17:00) follow its dated exceptions:
/// an opened Saturday, a Wednesday closed from 09:00, a Thursday afternoon closed, a Friday holiday
/// opened for two hours; and a booking on a day closed after it was made is flagged.
async fn calendar_exceptions() {
    let t = boot("exceptions", &[]).await;
    let a = t.admin.clone();
    let ist: Tz = "Asia/Kolkata".parse().unwrap();
    let monday = next(Utc::now().with_timezone(&ist).date_naive() + Duration::days(3), chrono::Weekday::Mon);
    let [tuesday, wednesday, thursday, friday, saturday] = [1, 2, 3, 4, 5].map(|n| monday + Duration::days(n));
    let day_hours = json!([["09:00", "12:00"], ["14:00", "17:00"]]);
    let calendar = |exceptions: Value| {
        json!({"zone": "Asia/Kolkata", "weekends": ["sat", "sun"], "holidays": [friday.to_string()],
               "hours": {"mon": day_hours, "tue": day_hours, "wed": day_hours, "thu": day_hours, "fri": day_hours}, "exceptions": exceptions})
    };
    t.k.put_logic_calendar(
        &a,
        "clinic",
        &calendar(json!({
            saturday.to_string(): {"open": true, "hours": [["10:00", "12:00"]]},
            wednesday.to_string(): {"open": false, "hours": [["09:00", "24:00"]]},
            thursday.to_string(): {"open": false, "hours": [["14:00", "24:00"]]},
            friday.to_string(): {"open": true, "hours": [["10:00", "12:00"]]},
        })),
    )
    .await
    .unwrap();
    t.insert(&a, "BookingSettings", json!({"public_page": true, "min_notice_minutes": 0, "max_advance_days": 60, "slot_interval_minutes": 60})).await;
    let staff = t.insert(&a, "BookingStaff", json!({"display_name": "Dr Rao", "email": "rao@exceptions.test", "calendar": "clinic"})).await;
    let svc = uid(&t.insert(&a, "BookingService", json!({"service_name": "Checkup", "duration_minutes": 60, "staff": [{"staff": sid(&staff)}]})).await);
    let who = sid(&staff);
    let day = |d: NaiveDate| {
        let (t, who) = (&t, &who);
        async move { times_for(&t.get_pub(&format!("/slots?service={svc}&from={d}&to={d}&time_zone=Asia/Kolkata")).await, who) }
    };
    assert_eq!(day(monday).await, ["09:00", "10:00", "11:00", "14:00", "15:00", "16:00"], "a plain weekday");
    assert_eq!(day(saturday).await, ["10:00", "11:00"], "a weekend day opened by an exception");
    assert!(day(wednesday).await.is_empty(), "closed from 09:00 on");
    assert_eq!(day(thursday).await, ["09:00", "10:00", "11:00"], "only the afternoon closed");
    assert_eq!(day(friday).await, ["10:00", "11:00"], "a holiday opened by an exception");
    // The utilisation report counts the calendar's open time too.
    let available = |d: NaiveDate| {
        let (t, a) = (&t, &a);
        async move {
            t.report(a, "bookings_staff_utilization", &[("from_date", d.to_string()), ("to_date", d.to_string())]).await["rows"][0]["available_minutes"].clone()
        }
    };
    assert_eq!(
        (available(monday).await, available(wednesday).await, available(thursday).await, available(friday).await, available(saturday).await),
        (json!(360), json!(0), json!(180), json!(120), json!(120)),
        "open minutes by the calendar, exceptions and holidays included"
    );

    // Booked on Tuesday; then an exception closes that Tuesday: the booking stays, flagged; reopened, cleared.
    let b =
        t.book(json!({"service": svc.to_string(), "start_time": rfc(local(ist, tuesday, "10:00")), "name": "Guest", "email": "g@example.test"})).await.unwrap();
    let bid = uid(&t.find_one("Booking", json!({"number": b["booking"]["number"]})).await);
    t.maintain(Utc::now()).await;
    assert_eq!(t.get("Booking", bid).await["closed_clash"], json!(false));
    let closed = |tue: Value| {
        calendar(json!({
            saturday.to_string(): {"open": true, "hours": [["10:00", "12:00"]]},
            wednesday.to_string(): {"open": false, "hours": [["09:00", "24:00"]]},
            thursday.to_string(): {"open": false, "hours": [["14:00", "24:00"]]},
            friday.to_string(): {"open": true, "hours": [["10:00", "12:00"]]},
            tuesday.to_string(): tue,
        }))
    };
    t.k.put_logic_calendar(&a, "clinic", &closed(json!({"open": false}))).await.unwrap();
    t.maintain(Utc::now()).await;
    assert_eq!(t.get("Booking", bid).await["closed_clash"], json!(true), "an exception closes the booked time");
    t.k.put_logic_calendar(&a, "clinic", &closed(json!({"open": false, "hours": [["14:00", "24:00"]]}))).await.unwrap();
    t.maintain(Utc::now()).await;
    assert_eq!(t.get("Booking", bid).await["closed_clash"], json!(false), "only the afternoon closed: the morning booking is fine again");
}

#[test]
fn service_rules_end_to_end() {
    run(service_rules());
}

/// The workspace asks 2 hours' notice, a day's cancellation window, no approval and a reminder a
/// day ahead; "Walk-in Consult" sets its own: no notice, approval, cancel until the start, a reminder
/// 30 minutes ahead. "Standard" sets nothing and follows the workspace.
async fn service_rules() {
    let t = boot("rules", &[]).await;
    let a = t.admin.clone();
    t.insert(
        &a,
        "BookingSettings",
        json!({"public_page": true, "min_notice_minutes": 120, "max_advance_days": 60, "slot_interval_minutes": 60,
               "cancellation_window_hours": 24, "reschedule_window_hours": 24, "reminders": [{"minutes_before": 1440}]}),
    )
    .await;
    let all_day: Vec<Value> = WEEK.iter().map(|d| json!({"weekday": d, "start_time": "00:00", "end_time": "24:00"})).collect();
    let s1 =
        t.insert(&a, "BookingStaff", json!({"display_name": "Lee", "email": "lee@rules.test", "time_zone": "Asia/Kolkata", "working_hours": all_day})).await;
    let s2 =
        t.insert(&a, "BookingStaff", json!({"display_name": "Kay", "email": "kay@rules.test", "time_zone": "Asia/Kolkata", "working_hours": all_day})).await;
    let walk_in = uid(&t
        .insert(
            &a,
            "BookingService",
            json!({"service_name": "Walk-in Consult", "duration_minutes": 30, "staff": [{"staff": sid(&s1)}], "min_notice_minutes": 0,
                   "approval_required": "Yes", "cancellation_window_hours": 0, "reminders": [{"minutes_before": 30}]}),
        )
        .await);
    let standard = uid(&t.insert(&a, "BookingService", json!({"service_name": "Standard", "duration_minutes": 30, "staff": [{"staff": sid(&s2)}]})).await);
    // The next whole hour at least an hour away: inside the workspace's notice, outside the walk-in's.
    let ist: Tz = "Asia/Kolkata".parse().unwrap();
    let soon = {
        let l = (Utc::now() + Duration::minutes(59)).with_timezone(&ist);
        local(ist, l.date_naive(), &format!("{:02}:00", chrono::Timelike::hour(&l))) + Duration::hours(1)
    };
    let book = |svc: Uuid, at: DateTime<Utc>| {
        let t = &t;
        async move { t.book(json!({"service": svc.to_string(), "start_time": rfc(at), "name": "Guest", "email": "g@example.test"})).await }
    };
    // Notice: the service's 0 wins; the other service's empty one falls back to the workspace's 2 hours.
    let e = book(standard, soon).await.unwrap_err();
    assert!(messages(&e).contains("minimum notice"), "{}", messages(&e));
    let mine = book(walk_in, soon).await.expect("no notice for walk-ins");
    // Approval: the service's Yes wins over the workspace's off; the other is confirmed at once.
    assert_eq!(mine["booking"]["status"], json!("Pending"));
    let theirs = book(standard, soon + Duration::hours(2)).await.unwrap();
    assert_eq!(theirs["booking"]["status"], json!("Confirmed"));
    // Cancellation window: until the start for the walk-in; a day for the other, so not online now.
    assert_eq!((mine["booking"]["can_cancel"].clone(), theirs["booking"]["can_cancel"].clone()), (json!(true), json!(false)));
    let e = t.post_pub(&format!("/manage/{}/cancel", theirs["token"].as_str().unwrap()), json!({})).await.unwrap_err();
    assert!(messages(&e).contains("24 hours"), "{}", messages(&e));
    // Reminders: 30 minutes before the walk-in (confirmed now); none for the other inside its day-ahead
    // reminder (booked after it was due).
    let id = uid(&t.find_one("Booking", json!({"number": mine["booking"]["number"]})).await);
    t.act(&a, "Booking", id, "confirm", json!({})).await;
    t.maintain(soon - Duration::minutes(29)).await;
    let keys = t.texts("select key from bookings_notice where tenant_id = $1 and booking_id = $2 and kind = 'reminder'", Some(id)).await;
    assert_eq!(keys, [format!("30@{}", soon.timestamp())], "the service's offset");
    t.post_pub(&format!("/manage/{}/cancel", mine["token"].as_str().unwrap()), json!({})).await.expect("cancelled online until the start");
}

/// One staff member, one service, public bookings confirmed at once: what the wording tests share.
async fn wording_setup(t: &T, service: Value) -> (Uuid, Ctx, Ctx) {
    let a = t.admin.clone();
    let every: Vec<Value> = WEEK.iter().map(|d| json!({"weekday": d, "start_time": "09:00", "end_time": "18:00"})).collect();
    let manager = t.user("manager@wording.test", &["Bookings Manager"]).await;
    t.insert(
        &manager,
        "BookingSettings",
        json!({"public_page": true, "min_notice_minutes": 0, "max_advance_days": 60, "slot_interval_minutes": 30, "approval_required": false,
               "cancellation_window_hours": 0, "reschedule_window_hours": 0}),
    )
    .await;
    let mira = t
        .insert(&manager, "BookingStaff", json!({"display_name": "Mira", "email": "mira@wording.test", "time_zone": "Asia/Kolkata", "working_hours": every}))
        .await;
    let mut svc = json!({"service_name": "Facial", "duration_minutes": 60, "staff": [{"staff": sid(&mira)}]});
    svc.as_object_mut().unwrap().extend(service.as_object().unwrap().clone());
    let facial = uid(&t.insert(&manager, "BookingService", svc).await);
    let mira_user = t.user("mira@wording.test", &["Bookings User"]).await;
    let _ = a;
    (facial, manager, mira_user)
}

#[test]
fn wording_end_to_end() {
    run(wording());
}

/// Every message is a template a workspace edits; guests are written to in their language; what they typed is escaped.
async fn wording() {
    let t = boot("wording", &["comms", "bookings_comms"]).await;
    let a = t.admin.clone();
    let ist: Tz = "Asia/Kolkata".parse().unwrap();
    let day = Utc::now().with_timezone(&ist).date_naive() + Duration::days(3);
    let at = |hhmm: &str| local(ist, day, hhmm);
    let (facial, manager, mira) =
        wording_setup(&t, json!({"price": "0", "location_type": "Video", "location_details": "https://meet.example.test/x?a=1&b=2"})).await;
    let book = |hhmm: &'static str, name: &'static str, email: &'static str, extra: Value| {
        let t = &t;
        async move {
            let mut body = json!({"service": facial.to_string(), "start_time": rfc(at(hhmm)), "name": name, "email": email});
            body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            let v = t.book(body).await.expect("booked");
            uid(&t.find_one("Booking", json!({"number": v["booking"]["number"]})).await)
        }
    };

    // ───────────── the defaults: each one is a template the platform accepts and can render ─────────────
    let defaults: Vec<ferrum_meta::MessageDef> = a.schema.messages.iter().filter(|m| m.key.starts_with("bookings.")).cloned().collect();
    assert_eq!(defaults.len(), 17, "nine to guests, eight to staff: {:?}", defaults.iter().map(|m| m.key.clone()).collect::<Vec<_>>());
    let first = book("10:00", "<script>alert(1)</script>", "asha@example.test", json!({})).await;
    for def in &defaults {
        t.k.save_message_template(&a, def).await.unwrap_or_else(|e| panic!("{} is refused: {e:?}", def.key));
        t.k.reset_message_template(&a, &def.key).await.unwrap();
        let channel = if def.channels.iter().any(|c| c == "email") { "email" } else { "inapp" };
        let p = t.k.preview_message(&a, &json!(def.key), channel, None, Some(first)).await.unwrap_or_else(|e| panic!("{} does not render: {e:?}", def.key));
        assert!(!p["message"].to_string().contains("{{"), "{}: {p}", def.key);
    }
    let preview = t.k.preview_message(&a, &json!("bookings.guest_confirmed"), "email", None, Some(first)).await.unwrap();
    let html = preview["message"]["html"].as_str().unwrap();
    assert!(html.contains("Facial") && html.contains("Mira") && html.contains("BKG-"), "{html}");

    // ───────────── what guests typed is escaped, and a cancelled booking carries no links ─────────────
    t.maintain(Utc::now()).await;
    let mails = t.mails_to("asha@example.test").await;
    assert_eq!(mails.len(), 1);
    let content = &shown(mails[0]["content"].as_str().unwrap());
    assert!(content.contains("&lt;script&gt;") && !content.contains("<script>"), "{content}");
    assert!(content.contains("Video: https://meet.example.test/x?a=1&amp;b=2"), "{content}");
    assert!(mails[0]["subject"].as_str().unwrap().starts_with("Booking confirmed: Facial, "));
    t.act(&manager, "Booking", first, "cancel_booking", json!({"reason": "Sick & sorry"})).await;
    t.maintain(Utc::now()).await;
    let mails = t.mails_to("asha@example.test").await;
    let cancelled = &shown(mails.last().unwrap()["content"].as_str().unwrap());
    assert!(mails.last().unwrap()["subject"].as_str().unwrap().starts_with("Booking cancelled:"));
    assert!(cancelled.contains("Sick &amp; sorry") && !cancelled.contains("href="), "{cancelled}");

    // ───────────── a script, a quote and a link typed as a name or a reason are text in the mail ─────────────
    let hostile = book("17:00", HOSTILE, "hostile@example.test", json!({})).await;
    t.maintain(Utc::now()).await;
    let mails = t.mails_to("hostile@example.test").await;
    shows_hostile_as_text(mails[0]["content"].as_str().unwrap());
    // In-app notes are plain text the interface prints as text: the name as typed, never read as markup.
    assert!(t.notes(&mira).await.contains(&format!("New booking: Facial with {HOSTILE}")), "{:?}", t.notes(&mira).await);
    t.act(&manager, "Booking", hostile, "cancel_booking", json!({"reason": HOSTILE})).await;
    t.maintain(Utc::now()).await;
    let mails = t.mails_to("hostile@example.test").await;
    assert_eq!(shows_hostile_as_text(mails.last().unwrap()["content"].as_str().unwrap()), 2, "the name and the reason");

    // ───────────── a workspace's wording is used, and a reset brings the default back ─────────────
    let mut own = serde_json::to_value(defaults.iter().find(|m| m.key == "bookings.guest_confirmed").unwrap()).unwrap();
    own["languages"]["en"]["email"]["subject"] = json!("Seen you in: {{ doc.service_name }}");
    t.k.save_message_template(&a, &serde_json::from_value(own.clone()).unwrap()).await.unwrap();
    book("11:00", "Ben", "ben@example.test", json!({})).await;
    t.maintain(Utc::now()).await;
    assert_eq!(t.mails_to("ben@example.test").await[0]["subject"], json!("Seen you in: Facial"));
    t.k.reset_message_template(&a, "bookings.guest_confirmed").await.unwrap();
    book("12:00", "Cy", "cy@example.test", json!({})).await;
    t.maintain(Utc::now()).await;
    assert!(t.mails_to("cy@example.test").await[0]["subject"].as_str().unwrap().starts_with("Booking confirmed: Facial"));

    // ───────────── a guest gets the language they used on the booking page, when the template has it ─────────────
    own["languages"]["hi"] = json!({"email": {"subject": "पुष्टि: {{ doc.service_name }}", "body": "<p>नमस्ते</p>"}});
    t.k.save_message_template(&a, &serde_json::from_value(own).unwrap()).await.unwrap();
    let hi = book("13:00", "Di", "di@example.test", json!({"language": "hi"})).await;
    let fr = book("14:00", "Eve", "eve@example.test", json!({"language": "fr"})).await;
    let odd = book("15:00", "Fay", "fay@example.test", json!({"language": "x y<z"})).await;
    t.maintain(Utc::now()).await;
    assert!(t.mails_to("di@example.test").await[0]["subject"].as_str().unwrap().starts_with("पुष्टि: Facial"));
    assert_eq!(t.mails_to("eve@example.test").await[0]["subject"], json!("Seen you in: Facial"), "no French: the English the workspace wrote");
    assert_eq!(t.get("Booking", hi).await["guest_language"], json!("hi"));
    assert_eq!(t.get("Booking", fr).await["guest_language"], json!("fr"));
    assert!(t.get("Booking", odd).await["guest_language"].is_null(), "an odd tag is not kept, and does not stop the booking");
    t.k.reset_message_template(&a, "bookings.guest_confirmed").await.unwrap();

    // ───────────── a staff member who is nobody's user cannot be told, and that is not an error ─────────────
    let every: Vec<Value> = WEEK.iter().map(|d| json!({"weekday": d, "start_time": "09:00", "end_time": "18:00"})).collect();
    let ghost = t
        .insert(&manager, "BookingStaff", json!({"display_name": "Ghost", "email": "nobody@wording.test", "time_zone": "Asia/Kolkata", "working_hours": every}))
        .await;
    t.update(&manager, "BookingService", facial, json!({"staff": [{"staff": sid(&ghost)}]})).await;
    book("16:00", "Gus", "gus@example.test", json!({})).await;
    t.maintain(Utc::now()).await;
    assert_eq!(t.mails_to("gus@example.test").await.len(), 1);
}

#[test]
fn staff_reminders_end_to_end() {
    run(staff_reminders());
}

/// A workspace that switches it on reminds the booked staff member too: once per offset, once for a whole class.
async fn staff_reminders() {
    let t = boot("remind", &[]).await;
    let ist: Tz = "Asia/Kolkata".parse().unwrap();
    let day = Utc::now().with_timezone(&ist).date_naive() + Duration::days(4);
    let at = |hhmm: &str| local(ist, day, hhmm);
    let every: Vec<Value> = WEEK.iter().map(|d| json!({"weekday": d, "start_time": "09:00", "end_time": "18:00"})).collect();
    let manager = t.user("manager@remind.test", &["Bookings Manager"]).await;
    let settings = uid(&t
        .insert(
            &manager,
            "BookingSettings",
            json!({"public_page": true, "min_notice_minutes": 0, "max_advance_days": 60, "slot_interval_minutes": 30, "approval_required": false,
                   "reminders": [{"minutes_before": 1440}, {"minutes_before": 60}]}),
        )
        .await);
    let mira = t
        .insert(&manager, "BookingStaff", json!({"display_name": "Mira", "email": "mira@remind.test", "time_zone": "Asia/Kolkata", "working_hours": every}))
        .await;
    let mira_user = t.user("mira@remind.test", &["Bookings User"]).await;
    let one =
        |name: &str, capacity: i64| json!({"service_name": name, "duration_minutes": 60, "capacity": capacity, "price": "0", "staff": [{"staff": sid(&mira)}]});
    let facial = uid(&t.insert(&manager, "BookingService", one("Facial", 1)).await);
    let yoga = uid(&t.insert(&manager, "BookingService", one("Yoga", 4)).await);
    let book = |svc: Uuid, hhmm: &'static str, name: &'static str, email: &'static str| {
        let t = &t;
        async move {
            let v = t.book(json!({"service": svc.to_string(), "start_time": rfc(at(hhmm)), "name": name, "email": email})).await.expect("booked");
            uid(&t.find_one("Booking", json!({"number": v["booking"]["number"]})).await)
        }
    };
    let titled = |title: &'static str| {
        let t = &t;
        async move { t.scalar(&format!("select count(*) from notification where tenant_id = $1 and title = '{title}' and $2::uuid is null"), None).await }
    };

    // ───────────── off unless the workspace says so ─────────────
    let liam = book(facial, "10:00", "Liam Park", "liam@example.test").await;
    t.maintain(Utc::now()).await;
    let before = t.notes(&mira_user).await;
    t.maintain(at("10:00") - Duration::minutes(1439)).await;
    assert_eq!(t.notes(&mira_user).await, before, "the setting is empty: the guest is reminded, the staff member is not");
    assert_eq!(t.scalar("select count(*) from bookings_notice where tenant_id = $1 and booking_id = $2 and key like 'staff:%'", Some(liam)).await, 0);

    // ───────────── only a manager switches it on ─────────────
    let refused = t.k.update(&mira_user, "BookingSettings", settings, obj(json!({"remind_staff": true})), None).await;
    assert!(refused.is_err(), "a Bookings User cannot");
    t.update(&manager, "BookingSettings", settings, json!({"remind_staff": true})).await;

    // ───────────── once per offset ─────────────
    let maya = book(facial, "13:00", "Maya Rao", "maya@example.test").await;
    t.maintain(Utc::now()).await;
    t.maintain(at("13:00") - Duration::minutes(1439)).await;
    t.maintain(at("13:00") - Duration::minutes(1439)).await;
    assert_eq!(titled("Coming up: Facial with Maya Rao").await, 1, "the day before, once");
    t.maintain(at("13:00") - Duration::minutes(30)).await;
    t.maintain(at("13:00") - Duration::minutes(10)).await;
    assert_eq!(titled("Coming up: Facial with Maya Rao").await, 2, "a day before and an hour before, once each");

    // ───────────── a moved booking is reminded at its new time ─────────────
    t.act(&manager, "Booking", maya, "reschedule", json!({"start_time": rfc(at("16:00"))})).await;
    t.maintain(at("16:00") - Duration::minutes(1439)).await;
    assert_eq!(titled("Coming up: Facial with Maya Rao").await, 3);

    // ───────────── a class is one reminder ─────────────
    let ann = book(yoga, "11:00", "Ann", "ann@example.test").await;
    let bo = book(yoga, "11:00", "Bo", "bo@example.test").await;
    t.maintain(Utc::now()).await;
    t.maintain(at("11:00") - Duration::minutes(1439)).await;
    t.maintain(at("11:00") - Duration::minutes(1439)).await;
    let yoga_notes: Vec<String> = t.notes(&mira_user).await.into_iter().filter(|n| n.starts_with("Coming up: Yoga")).collect();
    assert_eq!(yoga_notes, ["Coming up: Yoga (2 booked)"], "one for the session, not one per seat");
    let mut claims = t
        .texts(
            "select channel from bookings_notice where tenant_id = $1 and key like 'staff:1440@%' and booking_id in (select id from e_booking where tenant_id = $1 and service = $2) order by channel",
            Some(yoga),
        )
        .await;
    claims.sort();
    assert_eq!(claims, ["in_app", "skipped"], "one told, the other recorded as skipped: {ann} {bo}");

    // ───────────── the person who made the booking is still reminded ─────────────
    t.insert(&mira_user, "Booking", json!({"service": facial.to_string(), "staff": sid(&mira), "start_time": rfc(at("15:00")), "guest_name": "Zed"})).await;
    t.maintain(at("15:00") - Duration::minutes(1439)).await;
    assert!(t.notes(&mira_user).await.contains(&"Coming up: Facial with Zed".to_string()), "she made it herself and still gets the reminder");
}

#[test]
fn wording_without_the_mail_app_end_to_end() {
    run(wording_without_the_mail_app());
}

/// Without the Mail app the server's own mailer sends the same words, through the platform's message log.
async fn wording_without_the_mail_app() {
    let sent = Arc::new(Sent::default());
    let t = boot_with("plain", &[], Some(sent.clone())).await;
    let ist: Tz = "Asia/Kolkata".parse().unwrap();
    let day = Utc::now().with_timezone(&ist).date_naive() + Duration::days(3);
    let (facial, manager, mira) = wording_setup(&t, json!({"price": "0"})).await;
    let v = t
        .book(json!({"service": facial.to_string(), "start_time": rfc(local(ist, day, "10:00")), "name": HOSTILE, "email": "pat@example.test"}))
        .await
        .unwrap();
    t.maintain(Utc::now()).await;
    let rows =
        t.texts("select template || '/' || channel from message_send where tenant_id = $1 and recipient = 'pat@example.test' and $2::uuid is null", None).await;
    assert_eq!(rows, ["bookings.guest_confirmed/email"]);
    t.k.dispatch_outbox_once().await.unwrap();
    let mails = sent.0.lock().unwrap().clone();
    assert_eq!(mails.len(), 1, "{mails:?}");
    assert!(mails[0].0 == "pat@example.test" && mails[0].1.starts_with("Booking confirmed: Facial"), "{mails:?}");
    // What the guest typed is escaped on this path too, in the guest's mail and the reason a cancellation gives.
    shows_hostile_as_text(&mails[0].2);
    assert!(t.notes(&mira).await.contains(&format!("New booking: Facial with {HOSTILE}")), "{:?}", t.notes(&mira).await);
    let booking = uid(&t.find_one("Booking", json!({"number": v["booking"]["number"]})).await);
    t.act(&manager, "Booking", booking, "cancel_booking", json!({"reason": HOSTILE})).await;
    t.maintain(Utc::now()).await;
    t.k.dispatch_outbox_once().await.unwrap();
    let mails = sent.0.lock().unwrap().clone();
    assert!(mails.len() == 2 && mails[1].1.starts_with("Booking cancelled: Facial"), "{mails:?}");
    assert_eq!(shows_hostile_as_text(&mails[1].2), 2, "the name and the reason");
}

#[test]
fn guests_become_clients_end_to_end() {
    run(guests_become_clients());
}

/// A guest who books is a customer at once: one of their own made from what they typed on the public
/// page, never one found by that address (a typed address proves nothing, A11 D4); staff booking a
/// caller find the customer by the phone's digits; erasing the guest erases the customer too.
async fn guests_become_clients() {
    let t = boot("visit", &["commerce"]).await;
    let a = t.admin.clone();
    let ist: Tz = "Asia/Kolkata".parse().unwrap();
    let day = Utc::now().with_timezone(&ist).date_naive() + Duration::days(3);
    // ERP finds a staff booking's customer through an operation its company carries (bookings-interapp).
    let inr = t.find_one("Currency", json!({"code": "INR"})).await;
    t.insert(&a, "Company", json!({"company_name": "Visit Clinic", "abbr": "VC", "default_currency": inr["id"]})).await;
    t.insert(&a, "BookingSettings", json!({"public_page": true, "min_notice_minutes": 0, "max_advance_days": 60, "slot_interval_minutes": 60})).await;
    let every: Vec<Value> = WEEK.iter().map(|d| json!({"weekday": d, "start_time": "09:00", "end_time": "18:00"})).collect();
    let staff =
        t.insert(&a, "BookingStaff", json!({"display_name": "Noor", "email": "noor@visit.test", "time_zone": "Asia/Kolkata", "working_hours": every})).await;
    let svc = uid(&t.insert(&a, "BookingService", json!({"service_name": "Visit", "duration_minutes": 60, "staff": [{"staff": sid(&staff)}]})).await);
    let book = |hhmm: &'static str, email: &'static str| {
        let t = &t;
        async move {
            let v = t
                .book(json!({"service": svc.to_string(), "start_time": rfc(local(ist, day, hhmm)), "name": "Ravi Kumar", "email": email, "phone": "+91 98200 12345"}))
                .await
                .expect("booked");
            t.find_one("Booking", json!({"number": v["booking"]["number"]})).await
        }
    };
    let customers = |email: &'static str| {
        let t = &t;
        async move { t.scalar(&format!("select count(*) from e_customer where tenant_id = $1 and lower(email) = '{email}'"), None).await }
    };
    let first = book("09:00", "ravi@example.test").await;
    assert_eq!(customers("ravi@example.test").await, 1, "a customer at once");
    let again = book("10:00", "Ravi@Example.test").await;
    assert_eq!(customers("ravi@example.test").await, 2, "the same address typed twice: a customer for each booking");
    assert_ne!(first["customer"], again["customer"], "the second is never found by the first's address");
    let cust = t.get("Customer", first["customer"].as_str().unwrap().parse().unwrap()).await;
    assert_eq!((cust["customer_name"].clone(), cust["customer_type"].clone()), (json!("Ravi Kumar"), json!("Individual")));
    // An existing customer is never linked by an address a guest typed.
    let known = uid(&t.insert(&a, "Customer", json!({"customer_name": "Sara Ali", "customer_type": "Individual", "email": "sara@example.test"})).await);
    assert_ne!(book("11:00", "sara@example.test").await["customer"], json!(known.to_string()));
    // A web shop's guest with the address is not: anyone may type anyone's address at a guest checkout.
    let guest = json!({"customer_name": "Lee at the shop", "customer_type": "Individual", "email": "lee@example.test", "commerce_guest": true});
    let guest = uid(&t.insert(&ferrum_domain::util::sys(&a), "Customer", guest).await);
    assert_ne!(book("16:00", "lee@example.test").await["customer"], json!(guest.to_string()), "a customer of their own");
    // Two bookings for one new address at the same moment: a customer each.
    let (x, y) = tokio::join!(book("12:00", "pat@example.test"), book("13:00", "pat@example.test"));
    assert_eq!(customers("pat@example.test").await, 2);
    assert_ne!(x["customer"], y["customer"]);
    // Without an email (staff booking a caller), the phone's digits find the customer.
    let call = t
        .insert(
            &a,
            "Booking",
            json!({"service": svc.to_string(), "start_time": rfc(local(ist, day, "14:00")), "guest_name": "R. Kumar", "guest_phone": "098200-12345"}),
        )
        .await;
    assert_ne!(call["customer"], first["customer"], "different digits (a leading 0): not assumed the same person");
    let call = t
        .insert(
            &a,
            "Booking",
            json!({"service": svc.to_string(), "start_time": rfc(local(ist, day, "15:00")), "guest_name": "R. Kumar", "guest_phone": "+91-98200-12345"}),
        )
        .await;
    assert_eq!(call["customer"], first["customer"], "the same digits");
    // Erasing the guest reaches the customer made for them, as it reaches the booking's guest fields.
    t.k.erase_personal_data(&a, "ravi@example.test", "the guest asked").await.expect("erased");
    let (b, c) = (t.get("Booking", uid(&first)).await, t.get("Customer", uid(&cust)).await);
    assert!(b["guest_email"].is_null() && c["email"].is_null(), "booking {} customer {}", b["guest_email"], c["email"]);
    assert_ne!(c["customer_name"], json!("Ravi Kumar"));
}

#[test]
fn a_guest_is_never_matched_to_an_existing_customer() {
    run(guest_never_matched());
}

/// A public booking is never put on an existing customer because the guest typed that customer's
/// email or phone (A11 D4): the guest gets a customer of their own, and the existing customer gains
/// nothing. A booking staff make for that customer keeps them.
async fn guest_never_matched() {
    let t = boot("match", &[]).await;
    let a = t.admin.clone();
    let ist: Tz = "Asia/Kolkata".parse().unwrap();
    let day = Utc::now().with_timezone(&ist).date_naive() + Duration::days(3);
    // With a company, so that ERP's matching (a staff booking's) is there to be wrongly reached.
    let inr = t.find_one("Currency", json!({"code": "INR"})).await;
    t.insert(&a, "Company", json!({"company_name": "Match Clinic", "abbr": "MC", "default_currency": inr["id"]})).await;
    t.insert(&a, "BookingSettings", json!({"public_page": true, "min_notice_minutes": 0, "max_advance_days": 60, "slot_interval_minutes": 60})).await;
    let every: Vec<Value> = WEEK.iter().map(|d| json!({"weekday": d, "start_time": "09:00", "end_time": "18:00"})).collect();
    let staff =
        t.insert(&a, "BookingStaff", json!({"display_name": "Noor", "email": "noor@match.test", "time_zone": "Asia/Kolkata", "working_hours": every})).await;
    let svc = uid(&t.insert(&a, "BookingService", json!({"service_name": "Visit", "duration_minutes": 60, "staff": [{"staff": sid(&staff)}]})).await);
    let known = uid(&t
        .insert(&a, "Customer", json!({"customer_name": "Sara Ali", "customer_type": "Individual", "email": "sara@example.test", "phone": "+91 98200 12345"}))
        .await);
    let on_known = || t.scalar("select count(*) from e_booking where tenant_id = $1 and customer = $2", Some(known));
    let book = |hhmm: &'static str, email: &'static str, phone: &'static str| {
        let t = &t;
        async move {
            let body = json!({"service": svc.to_string(), "start_time": rfc(local(ist, day, hhmm)), "name": "Someone Else", "email": email, "phone": phone});
            let v = t.book(body).await.expect("booked");
            t.find_one("Booking", json!({"number": v["booking"]["number"]})).await
        }
    };
    // The customer's own email (another case), then their phone with an address of the guest's own.
    for b in [book("09:00", "Sara@Example.test", "").await, book("10:00", "someone@example.test", "+91-98200-12345").await] {
        let own: Uuid = b["customer"].as_str().expect("a customer of their own").parse().unwrap();
        assert_ne!(own, known);
        let c = t.get("Customer", own).await;
        assert_eq!((c["customer_name"].clone(), c["customer_type"].clone()), (json!("Someone Else"), json!("Individual")));
    }
    assert_eq!(on_known().await, 0, "nothing of the guests' reaches the customer");
    let sara = t.get("Customer", known).await;
    assert_eq!((sara["customer_name"].clone(), sara["email"].clone()), (json!("Sara Ali"), json!("sara@example.test")), "the customer is unchanged");
    // Staff booking for the customer keep them.
    let staff_made =
        t.insert(&a, "Booking", json!({"service": svc.to_string(), "start_time": rfc(local(ist, day, "11:00")), "customer": known.to_string()})).await;
    assert_eq!(staff_made["customer"], json!(known.to_string()));
    assert_eq!(on_known().await, 1);
}

#[test]
fn video_meetings_end_to_end() {
    run(video_meetings());
}

/// A Video service without a link of its own gives each booking its own meeting (made when the booking
/// is confirmed, moved with it, ended when it is cancelled), and the guest's link is in the booking
/// the guest sees, the confirmation's text and its calendar entry. Without the Mail app, without a
/// meeting server, or with a link the service states itself, a booking is what it was.
async fn video_meetings() {
    // SAFETY: the tests of this file run one at a time (`run`).
    let meeting_server = |on: bool| unsafe {
        for (var, value) in [("FERRUM_MEET_URL", "wss://meet.clinic.test"), ("FERRUM_MEET_API_URL", "http://127.0.0.1:1")] {
            if on {
                std::env::set_var(var, value);
            } else {
                std::env::remove_var(var);
            }
        }
    };
    meeting_server(true);
    let t = boot("clinic", &["comms_app", "bookings_comms"]).await;
    // LiveKit's key and secret as the operator gives them to Comms' vault, bound to the meeting server's hosts.
    let comms = COMMS_VAULT.lock().unwrap_or_else(|e| e.into_inner()).clone().expect("Comms' handle");
    for (name, value) in [("meet.key", "APIclinic"), ("meet.secret", "clinic-secret")] {
        use ferrum_kernel::vault::{New, Rule, Scope, Zeroizing};
        let rule = Rule { reveal: name == "meet.key", hosts: vec!["meet.clinic.test".into(), "127.0.0.1".into()], ..Default::default() };
        comms.set(&t.k, Scope::Installation, name, New::Value(Zeroizing::new(value.as_bytes().to_vec())), rule).await.expect("set");
    }
    let a = t.admin.clone();
    let ist: Tz = "Asia/Kolkata".parse().unwrap();
    let day = Utc::now().with_timezone(&ist).date_naive() + Duration::days(3);
    t.insert(
        &a,
        "BookingSettings",
        json!({"public_page": true, "min_notice_minutes": 0, "max_advance_days": 60, "slot_interval_minutes": 60, "public_url": "https://clinic.test"}),
    )
    .await;
    let hours: Vec<Value> = WEEK.iter().map(|d| json!({"weekday": d, "start_time": "09:00", "end_time": "18:00"})).collect();
    let noor_user = t.user("noor@clinic.test", &["Bookings User"]).await;
    let noor =
        t.insert(&a, "BookingStaff", json!({"display_name": "Noor", "email": "noor@clinic.test", "time_zone": "Asia/Kolkata", "working_hours": hours})).await;
    let service = |name: &str, kind: &str, link: Option<&str>| {
        let (t, a, noor) = (&t, a.clone(), sid(&noor));
        let body = json!({"service_name": name, "duration_minutes": 60, "location_type": kind, "location_details": link, "staff": [{"staff": noor}]});
        async move { uid(&t.insert(&a, "BookingService", body).await) }
    };
    let consult = service("Video Consult", "Video", None).await;
    let webinar = service("Webinar", "Video", Some("https://meet.clinic.test/webinar")).await;
    let visit = service("Home Visit", "In Person", None).await;
    let book = |svc: Uuid, hhmm: &'static str, who: &'static str| {
        let t = &t;
        async move {
            let v = t.book(json!({"service": svc.to_string(), "start_time": rfc(local(ist, day, hhmm)), "name": who, "email": format!("{}@example.test", who.to_lowercase())})).await.expect("booked");
            (v.clone(), t.find_one("Booking", json!({"number": v["booking"]["number"]})).await)
        }
    };
    let find = |b: &Doc| {
        let (t, id) = (&t, uid(b));
        // The booking's meeting: a record of Comms', found by the record it belongs to (open first).
        async move {
            let mut found =
                t.list(&t.admin, "RecordMeeting", json!([["reference_entity", "=", "Booking"], ["reference_id", "=", id.to_string()]])).await.unwrap();
            found.sort_by_key(|m| !m.get("ended_at").is_none_or(Value::is_null));
            found.into_iter().next()
        }
    };
    let guest_site = |token: String| {
        let (k, tenant) = (t.k.clone(), t.tenant);
        async move {
            let site = k.hooks.site("comms").cloned().expect("comms site");
            site_call(&k, &site, tenant, "POST", "/meet/guest", Some(json!({"token": token})), "10.7.0.1").await
        }
    };

    // No public address yet: the booking stands as it always did, without a link.
    let (early, first) = book(consult, "09:00", "Early").await;
    assert_eq!((first["status"].clone(), first["location"].clone()), (json!("Confirmed"), Value::Null));
    assert_eq!(early["booking"]["location"], Value::Null);
    let comms_settings = uid(&t.find_one("CommsSettings", json!({})).await);
    t.update(&a, "CommsSettings", comms_settings, json!({"public_url": "https://clinic.test"})).await;

    // Confirmed at once: a meeting hosted by the staff member, the guest's link in the booking.
    let (view, ana) = book(consult, "10:00", "Ana").await;
    let meeting = find(&ana).await.expect("a meeting for the booking");
    assert_eq!(
        (meeting["host"].clone(), meeting["title"].clone(), meeting["ended_at"].clone()),
        (json!(noor_user.user.to_string()), json!("Video Consult"), Value::Null)
    );
    assert_eq!((instant(&meeting["starts_at"]), instant(&meeting["ends_at"])), (local(ist, day, "10:00"), local(ist, day, "11:00")));
    let link = ana["location"].as_str().expect("the link is the booking's location").to_string();
    assert!(link.starts_with(&format!("https://clinic.test/meet/guest/clinic/m.{}.", uid(&meeting).simple())), "{link}");
    assert_eq!(view["booking"]["location"], json!(link), "the guest sees it once booked");
    assert_eq!(t.get_pub(&format!("/manage/{}", view["token"].as_str().unwrap())).await["booking"]["location"], json!(link));
    // The early booking's meeting waited for the address: its next save gives the link.
    let other = find(&first).await.expect("its meeting was made");
    assert!(first["location"].is_null() && uid(&other) != uid(&meeting), "one meeting for each booking");
    let healed = t.act(&a, "Booking", uid(&first), "reschedule", json!({"start_time": rfc(local(ist, day, "16:00"))})).await;
    assert!(healed["location"].as_str().is_some_and(|l| l.contains(&format!("/m.{}.", uid(&other).simple()))), "{}", healed["location"]);
    let pass = guest_site(link.rsplit('/').next().unwrap().to_string()).await.expect("the guest joins with no account");
    assert!(String::from_utf8_lossy(&pass.body).contains("Video Consult"));
    // The confirmation and its calendar entry carry it; the reminder is written from the same booking.
    t.maintain(Utc::now()).await;
    let mails = t.mails_to("ana@example.test").await;
    assert_eq!(mails.len(), 1, "{mails:?}");
    assert!(mails[0]["content"].as_str().unwrap().contains(&format!("Video: {link}")));
    assert!(mails[0]["ics"].as_str().unwrap().replace("\r\n ", "").replace("\n ", "").contains(&link), "{}", mails[0]["ics"]);

    // Moved: the meeting moves and the guest's link stays the same.
    let moved = t.act(&a, "Booking", uid(&ana), "reschedule", json!({"start_time": rfc(local(ist, day, "14:00"))})).await;
    let after = find(&ana).await.unwrap();
    assert_eq!((uid(&after), instant(&after["starts_at"]), instant(&after["ends_at"])), (uid(&meeting), local(ist, day, "14:00"), local(ist, day, "15:00")));
    assert_eq!(moved["location"], json!(link));
    // Cancelled: the meeting is ended and the link stops working.
    t.act(&a, "Booking", uid(&ana), "cancel_booking", json!({})).await;
    let ended: Vec<Doc> = t.list(&t.admin, "RecordMeeting", json!([["reference_id", "=", uid(&ana).to_string()]])).await.unwrap();
    assert!(ended.len() == 1 && !ended[0]["ended_at"].is_null(), "{ended:?}");
    assert!(guest_site(link.rsplit('/').next().unwrap().to_string()).await.is_err(), "an ended meeting admits nobody");

    // Waiting for approval: no meeting until it is confirmed.
    let settings = uid(&t.find_one("BookingSettings", json!({})).await);
    t.update(&a, "BookingSettings", settings, json!({"approval_required": true})).await;
    let (_, bea) = book(consult, "12:00", "Bea").await;
    assert_eq!((bea["status"].clone(), find(&bea).await), (json!("Pending"), None));
    t.act(&noor_user, "Booking", uid(&bea), "confirm", json!({})).await;
    let confirmed = t.get("Booking", uid(&bea)).await;
    assert!(find(&bea).await.is_some() && confirmed["location"].as_str().is_some_and(|l| l.contains("/meet/guest/clinic/m.")));
    t.update(&a, "BookingSettings", settings, json!({"approval_required": false})).await;

    // A link the service states itself, and a service that is not video: as before.
    let (_, own) = book(webinar, "13:00", "Cy").await;
    assert_eq!((own["location"].clone(), find(&own).await), (json!("https://meet.clinic.test/webinar"), None));
    let (_, home) = book(visit, "14:00", "Di").await;
    assert_eq!((find(&home).await, home["location"].clone()), (None, Value::Null));

    // No meeting server: exactly today's behaviour.
    meeting_server(false);
    let (_, eve) = book(consult, "15:00", "Eve").await;
    assert_eq!((eve["status"].clone(), eve["location"].clone(), find(&eve).await), (json!("Confirmed"), Value::Null, None));
    meeting_server(true);

    // No Mail, Chat and Calendar app in the workspace: the same.
    let bare = boot("bare", &[]).await;
    let ba = bare.admin.clone();
    bare.insert(&ba, "BookingSettings", json!({"public_page": true, "min_notice_minutes": 0, "max_advance_days": 60, "slot_interval_minutes": 60})).await;
    let hours: Vec<Value> = WEEK.iter().map(|d| json!({"weekday": d, "start_time": "09:00", "end_time": "18:00"})).collect();
    let staff =
        bare.insert(&ba, "BookingStaff", json!({"display_name": "Noor", "email": "noor@bare.test", "time_zone": "Asia/Kolkata", "working_hours": hours})).await;
    let svc = uid(&bare
        .insert(
            &ba,
            "BookingService",
            json!({"service_name": "Video Consult", "duration_minutes": 60, "location_type": "Video", "staff": [{"staff": sid(&staff)}]}),
        )
        .await);
    let v = bare
        .book(json!({"service": svc.to_string(), "start_time": rfc(local(ist, day, "10:00")), "name": "Fay", "email": "fay@example.test"}))
        .await
        .expect("booked");
    let fay = bare.find_one("Booking", json!({"number": v["booking"]["number"]})).await;
    assert_eq!((fay["status"].clone(), fay["location"].clone()), (json!("Confirmed"), Value::Null));
    meeting_server(false);
}

/// What opens the test's vault: the database password of `url`, with Argon2id kept cheap for tests.
fn opener(url: &str) -> ferrum_kernel::vault::Opener {
    ferrum_kernel::vault::Opener {
        database_url: url.to_string(),
        file: "/nonexistent/root.key".into(),
        kdf: ferrum_kernel::vault::Kdf { m_kib: 64, t: 1, p: 1 },
        ..Default::default()
    }
}

#[test]
fn priorities_end_to_end() {
    run(priorities());
}

/// A guest who leaves the choice to the business gets the person with the higher priority while they are free;
/// rows saved before priority and weight existed are placed by load, as before; only a manager sets them.
async fn priorities() {
    let t = boot("rank", &[]).await;
    let ist: Tz = "Asia/Kolkata".parse().unwrap();
    let day = Utc::now().with_timezone(&ist).date_naive() + Duration::days(3);
    let at = |hhmm: &str| local(ist, day, hhmm);
    let every: Vec<Value> = WEEK.iter().map(|d| json!({"weekday": d, "start_time": "09:00", "end_time": "18:00"})).collect();
    let manager = t.user("manager@rank.test", &["Bookings Manager"]).await;
    t.insert(
        &manager,
        "BookingSettings",
        json!({"public_page": true, "min_notice_minutes": 0, "max_advance_days": 60, "slot_interval_minutes": 30, "approval_required": false}),
    )
    .await;
    let one =
        |name: &str| json!({"display_name": name, "email": format!("{}@rank.test", name.to_lowercase()), "time_zone": "Asia/Kolkata", "working_hours": every});
    let (ana, raj) = (uid(&t.insert(&manager, "BookingStaff", one("Ana")).await), uid(&t.insert(&manager, "BookingStaff", one("Raj")).await));
    let svc = uid(&t
        .insert(
            &manager,
            "BookingService",
            json!({"service_name": "Massage", "duration_minutes": 60, "price": "0", "staff": [{"staff": ana.to_string()}, {"staff": raj.to_string(), "priority": 1}]}),
        )
        .await);
    let book = |hhmm: &'static str| {
        let t = &t;
        async move {
            let v = t
                .book(json!({"service": svc.to_string(), "staff": "any", "start_time": rfc(at(hhmm)), "name": "Guest", "email": "g@example.test"}))
                .await
                .expect("booked");
            t.find_one("Booking", json!({"number": v["booking"]["number"]})).await["staff"].as_str().unwrap().parse::<Uuid>().unwrap()
        }
    };

    // ───────────── the priority person while free, else the next ─────────────
    assert_eq!(book("10:00").await, raj, "Raj has priority 1");
    assert_eq!(book("11:00").await, raj, "still free: Raj again, though Ana has nothing that day");
    t.insert(&manager, "StaffTimeOff", json!({"staff": raj.to_string(), "from_time": rfc(at("12:00")), "to_time": rfc(at("13:00"))})).await;
    assert_eq!(book("12:00").await, ana, "Raj is off then");

    // ───────────── rows saved before this release: null in both, placed by load as before ─────────────
    let mut tx = t.k.db.tenant_tx(t.tenant).await.unwrap();
    sqlx::query("update e_booking_service__staff set priority = null, weight = null where tenant_id = $1 and parent_id = $2")
        .bind(t.tenant)
        .bind(svc)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(book("14:00").await, ana, "Ana has one booking that day, Raj two: the least booked");

    // ───────────── only a manager sets them ─────────────
    let raj_user = t.user("raj@rank.test", &["Bookings User"]).await;
    let refused =
        t.k.update(
            &raj_user,
            "BookingService",
            svc,
            obj(json!({"staff": [{"staff": ana.to_string()}, {"staff": raj.to_string(), "priority": 100, "weight": 9}]})),
            None,
        )
        .await;
    assert!(refused.is_err(), "a Bookings User cannot");
    t.update(&manager, "BookingService", svc, json!({"staff": [{"staff": ana.to_string(), "weight": 3}, {"staff": raj.to_string()}]})).await;
    let rows = t
        .texts(
            "select coalesce(priority, -1) || '/' || coalesce(weight, -1) from e_booking_service__staff where tenant_id = $1 and parent_id = $2 order by idx",
            Some(svc),
        )
        .await;
    assert_eq!(rows, ["0/3", "0/1"], "a new row takes the defaults");
}

#[test]
fn class_sessions_end_to_end() {
    run(class_sessions());
}

/// The field a refusal names.
fn refused_field(e: &Error) -> String {
    match e {
        Error::Validation(list) => list.first().map(|f| f.field.clone()).unwrap_or_default(),
        other => format!("not a field error: {other:?}"),
    }
}

/// A class session scheduled before anyone books it: it holds its teacher's time and its room, is what
/// guests are offered, keeps its own seats, and nothing is double-booked when requests race.
async fn class_sessions() {
    let t = boot("yoga", &[]).await;
    let ist: Tz = "Asia/Kolkata".parse().unwrap();
    let day = Utc::now().with_timezone(&ist).date_naive() + Duration::days(3);
    let at = |hhmm: &str| local(ist, day, hhmm);
    let every: Vec<Value> = WEEK.iter().map(|d| json!({"weekday": d, "start_time": "09:00", "end_time": "18:00"})).collect();
    let manager = t.user("manager@yoga.test", &["Bookings Manager"]).await;
    t.insert(
        &manager,
        "BookingSettings",
        json!({"public_page": true, "min_notice_minutes": 0, "max_advance_days": 60, "slot_interval_minutes": 60, "approval_required": false}),
    )
    .await;
    let person =
        |name: &str| json!({"display_name": name, "email": format!("{}@yoga.test", name.to_lowercase()), "time_zone": "Asia/Kolkata", "working_hours": every});
    let asha = uid(&t.insert(&manager, "BookingStaff", person("Asha")).await);
    let ben = uid(&t.insert(&manager, "BookingStaff", person("Ben")).await);
    let cara = uid(&t.insert(&manager, "BookingStaff", person("Cara")).await);
    let studio = uid(&t.insert(&manager, "BookingResource", json!({"resource_name": "Studio 1", "capacity": 1})).await);
    let yoga = uid(&t
        .insert(
            &manager,
            "BookingService",
            json!({"service_name": "Yoga", "duration_minutes": 60, "capacity": 10, "price": "0", "sessions_only": true,
                   "staff": [{"staff": asha.to_string()}, {"staff": ben.to_string()}], "resources": [{"resource": studio.to_string()}]}),
        )
        .await);
    let facial = uid(&t
        .insert(
            &manager,
            "BookingService",
            json!({"service_name": "Facial", "duration_minutes": 60, "price": "0", "staff": [{"staff": asha.to_string()}, {"staff": ben.to_string()}]}),
        )
        .await);
    let schedule = |who: Uuid, start: DateTime<Utc>, extra: Value| {
        let (t, manager) = (&t, &manager);
        async move {
            let mut v = json!({"service": yoga.to_string(), "staff": who.to_string(), "start_time": rfc(start)});
            v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            t.k.insert(manager, "BookingSession", obj(v)).await
        }
    };

    // ───────────── a session is scheduled, offered and booked ─────────────
    let ses = schedule(asha, at("17:00"), json!({"capacity": 3, "resource": studio.to_string()})).await.expect("scheduled");
    let key = ses["session_key"].as_str().unwrap().to_string();
    assert_eq!(key, format!("s/{}", uid(&ses).simple()));
    assert_eq!((ses["status"].clone(), ses["staff_name"].clone(), ses["service_name"].clone()), (json!("Scheduled"), json!("Asha"), json!("Yoga")));
    assert_eq!(ses["end_time"], json!(rfc(at("18:00"))));
    let slots = t.get_pub(&format!("/slots?service={yoga}&from={day}&to={day}&time_zone=Asia/Kolkata")).await;
    let offered: Vec<(String, i64)> = slots["days"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|d| d["slots"].as_array().unwrap().iter())
        .map(|s| (s["time"].as_str().unwrap().to_string(), s["seats_left"].as_i64().unwrap()))
        .collect();
    assert_eq!(offered, [("17:00".to_string(), 3)], "only the scheduled session, with its own seats");
    let guest =
        |n: &str| json!({"service": yoga.to_string(), "start_time": rfc(at("17:00")), "name": n, "email": format!("{}@example.test", n.to_lowercase())});
    for n in ["Ann", "Bo"] {
        let v = t.book(guest(n)).await.unwrap();
        let b = t.find_one("Booking", json!({"number": v["booking"]["number"]})).await;
        assert_eq!(
            (b["session_key"].as_str().unwrap(), b["staff"].clone(), b["resource"].clone()),
            (key.as_str(), json!(asha.to_string()), json!(studio.to_string()))
        );
    }
    let refused = t.post_pub("/book", json!({"service": yoga.to_string(), "start_time": rfc(at("10:00")), "name": "Cy", "email": "cy@example.test"})).await;
    assert!(refused.is_err(), "no session at 10:00: {refused:?}");

    // ───────────── a scheduled session holds its teacher's time against other bookings ─────────────
    let over = t
        .k
        .insert(&manager, "Booking", obj(json!({"service": facial.to_string(), "staff": asha.to_string(), "start_time": rfc(at("16:30")), "guest_name": "X"})))
        .await
        .unwrap_err();
    assert!(matches!(over, Error::Conflict(_)), "{over:?}");

    // ───────────── two requests race to schedule and to book the same time ─────────────
    for round in 0..10i64 {
        let start = local(ist, day + Duration::days(1 + round / 8), &format!("{:02}:00", 9 + round % 8));
        let booking = t.k.insert(
            &manager,
            "Booking",
            obj(json!({"service": facial.to_string(), "staff": ben.to_string(), "start_time": rfc(start), "guest_name": "Racer"})),
        );
        let (session, booking) = tokio::join!(schedule(ben, start, json!({})), booking);
        assert_eq!(session.is_ok() as u8 + booking.is_ok() as u8, 1, "round {round}: exactly one ({session:?}, {booking:?})");
    }

    // ───────────── two sessions of one teacher cannot overlap ─────────────
    let clash = schedule(asha, at("16:30"), json!({})).await.unwrap_err();
    assert!(matches!(clash, Error::Conflict(_)), "{clash:?}");
    let other = schedule(asha, at("11:00"), json!({})).await.expect("another time");
    let mut tx = t.k.db.tenant_tx(t.tenant).await.unwrap();
    let direct = sqlx::query("update e_booking_session set block_start = $3, block_end = $4 where tenant_id = $1 and id = $2")
        .bind(t.tenant)
        .bind(uid(&other))
        .bind(at("17:30"))
        .bind(at("18:30"))
        .execute(&mut *tx)
        .await;
    assert!(direct.unwrap_err().to_string().contains("bookings_sessions_do_not_overlap"), "the database refuses it too");
    drop(tx);

    // ───────────── outside hours, on time off, not a class, not their service ─────────────
    assert_eq!(refused_field(&schedule(asha, at("17:30"), json!({})).await.unwrap_err()), "start_time", "ends after 18:00");
    t.insert(&manager, "StaffTimeOff", json!({"staff": asha.to_string(), "from_time": rfc(at("13:00")), "to_time": rfc(at("14:00"))})).await;
    assert_eq!(refused_field(&schedule(asha, at("13:00"), json!({})).await.unwrap_err()), "start_time", "time off");
    let not_class =
        t.k.insert(&manager, "BookingSession", obj(json!({"service": facial.to_string(), "staff": asha.to_string(), "start_time": rfc(at("15:00"))}))).await;
    assert_eq!(refused_field(&not_class.unwrap_err()), "service");
    assert_eq!(refused_field(&schedule(cara, at("15:00"), json!({})).await.unwrap_err()), "staff", "Cara does not give Yoga");

    // ───────────── seats, deletion and edits ─────────────
    let sid_ = uid(&ses);
    let low = t.k.update(&manager, "BookingSession", sid_, obj(json!({"capacity": 1})), None).await.unwrap_err();
    assert_eq!(refused_field(&low), "capacity", "two seats are taken");
    t.update(&manager, "BookingSession", sid_, json!({"capacity": 2})).await;
    assert!(t.k.delete(&manager, "BookingSession", sid_, None).await.is_err(), "it has bookings");
    let moved = t.k.update(&manager, "BookingSession", sid_, obj(json!({"start_time": rfc(at("15:00"))})), None).await;
    assert!(moved.is_err(), "the time changes only by moving it");
    let teacher = t.k.update(&manager, "BookingSession", sid_, obj(json!({"staff": ben.to_string()})), None).await;
    assert!(teacher.is_err(), "the teacher too");
    t.k.delete(&manager, "BookingSession", uid(&other), None).await.expect("an empty session can be deleted");

    // ───────────── the last seat is not sold twice ─────────────
    t.update(&manager, "BookingSession", sid_, json!({"capacity": 3})).await;
    let (x, y) = tokio::join!(t.site("POST", "/book", Some(guest("Dee"))), t.site("POST", "/book", Some(guest("Eli"))));
    assert_eq!([&x, &y].iter().filter(|r| r.as_ref().is_ok_and(|r| r.0 == 201)).count(), 1, "one of two gets the last seat: {x:?} {y:?}");
    let mut late = guest("Fay");
    late["waitlist"] = json!(true);
    t.book(late).await.unwrap();
    assert_eq!(t.find_one("Booking", json!({"guest_email": "fay@example.test"})).await["status"], json!("Waitlisted"));
    assert_eq!(t.scalar("select coalesce(sum(seats), 0)::bigint from e_booking where tenant_id = $1 and session_key = (select session_key from e_booking_session where id = $2) and status = 'Confirmed'", Some(sid_)).await, 3);

    // ───────────── only a manager schedules ─────────────
    let ben_user = t.user("ben@yoga.test", &["Bookings User"]).await;
    let asked =
        t.k.insert(&ben_user, "BookingSession", obj(json!({"service": yoga.to_string(), "staff": ben.to_string(), "start_time": rfc(at("09:00"))}))).await;
    assert!(matches!(asked, Err(Error::Forbidden(_))), "{asked:?}");
    assert!(t.k.update(&ben_user, "BookingSession", sid_, obj(json!({"capacity": 9})), None).await.is_err());
    assert!(t.k.delete(&ben_user, "BookingSession", sid_, None).await.is_err());
}

#[test]
fn class_session_actions_end_to_end() {
    run(class_session_actions());
}

/// A class session is cancelled, moved and repeated as one thing: every seat goes with it, each guest is told once,
/// nothing lands on taken time, and a guest cancelling at the same moment is cancelled once.
async fn class_session_actions() {
    let t = boot("pilates", &["comms", "bookings_comms"]).await;
    let ist: Tz = "Asia/Kolkata".parse().unwrap();
    let day = Utc::now().with_timezone(&ist).date_naive() + Duration::days(3);
    let at = |hhmm: &str| local(ist, day, hhmm);
    let every: Vec<Value> = WEEK.iter().map(|d| json!({"weekday": d, "start_time": "09:00", "end_time": "18:00"})).collect();
    let manager = t.user("manager@pilates.test", &["Bookings Manager"]).await;
    t.insert(
        &manager,
        "BookingSettings",
        json!({"public_page": true, "min_notice_minutes": 0, "max_advance_days": 60, "slot_interval_minutes": 60, "approval_required": false,
               "cancellation_window_hours": 0, "reschedule_window_hours": 0}),
    )
    .await;
    let person = |name: &str| json!({"display_name": name, "email": format!("{}@pilates.test", name.to_lowercase()), "time_zone": "Asia/Kolkata", "working_hours": every});
    let asha = uid(&t.insert(&manager, "BookingStaff", person("Asha")).await);
    let ben = uid(&t.insert(&manager, "BookingStaff", person("Ben")).await);
    let room = |name: &str| json!({"resource_name": name, "capacity": 1});
    let (one, two) = (uid(&t.insert(&manager, "BookingResource", room("Room 1")).await), uid(&t.insert(&manager, "BookingResource", room("Room 2")).await));
    let pilates = uid(&t
        .insert(
            &manager,
            "BookingService",
            json!({"service_name": "Pilates", "duration_minutes": 60, "capacity": 10, "price": "0", "sessions_only": true,
                   "staff": [{"staff": asha.to_string()}, {"staff": ben.to_string()}],
                   "resources": [{"resource": one.to_string()}, {"resource": two.to_string()}]}),
        )
        .await);
    let facial = uid(&t
        .insert(
            &manager,
            "BookingService",
            json!({"service_name": "Facial", "duration_minutes": 60, "price": "0", "staff": [{"staff": asha.to_string()}, {"staff": ben.to_string()}]}),
        )
        .await);
    let schedule = |who: Uuid, start: DateTime<Utc>, extra: Value| {
        let (t, manager) = (&t, &manager);
        async move {
            let mut v = json!({"service": pilates.to_string(), "staff": who.to_string(), "start_time": rfc(start)});
            v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            uid(&t.insert(manager, "BookingSession", v).await)
        }
    };
    let book = |start: DateTime<Utc>, name: String, waitlist: bool| {
        let t = &t;
        async move {
            let email = format!("{}@example.test", name.to_lowercase());
            let v =
                t.book(json!({"service": pilates.to_string(), "start_time": rfc(start), "name": name, "email": email, "waitlist": waitlist})).await.unwrap();
            (uid(&t.find_one("Booking", json!({"number": v["booking"]["number"]})).await), v["token"].as_str().unwrap_or_default().to_string())
        }
    };
    let cancels = |all: &[String]| all.iter().filter(|s| s.starts_with("Booking cancelled")).count();

    // ───────────── cancelling a session cancels every seat and waitlist place, and tells each guest once ─────────────
    let s1 = schedule(asha, at("10:00"), json!({"capacity": 3})).await;
    let mut seats = Vec::new();
    for n in ["Ann", "Bo", "Cy"] {
        seats.push(book(at("10:00"), n.to_string(), false).await.0);
    }
    let (dee, _) = book(at("10:00"), "Dee".to_string(), true).await;
    assert_eq!(t.get("Booking", dee).await["status"], json!("Waitlisted"));
    t.maintain(Utc::now()).await;
    let out = t.act(&manager, "BookingSession", s1, "cancel_session", json!({"reason": "Teacher unwell"})).await;
    assert_eq!(out["cancelled"].as_array().unwrap().len(), 4, "{out}");
    assert_eq!(out["cancelled"][0], json!(dee.to_string()), "the waitlist place first: no freed seat is offered to it");
    for b in seats.iter().chain([&dee]) {
        let b = t.get("Booking", *b).await;
        assert_eq!(
            (b["status"].clone(), b["cancellation_reason"].clone(), b["cancelled_by"].clone()),
            (json!("Cancelled"), json!("Teacher unwell"), json!("Business"))
        );
    }
    assert!(t.get("Booking", dee).await["confirmed_at"].is_null(), "nobody is promoted out of a cancelled session");
    let s = t.get("BookingSession", s1).await;
    assert_eq!((s["status"].clone(), s["cancellation_reason"].clone()), (json!("Cancelled"), json!("Teacher unwell")));
    t.maintain(Utc::now()).await;
    t.maintain(Utc::now()).await;
    for email in ["ann@example.test", "bo@example.test", "cy@example.test"] {
        assert_eq!(cancels(&subjects_of(&t, email).await), 1, "{email}: one cancellation, the second round sends none");
    }
    assert!(t.action(&manager, "BookingSession", s1, "cancel_session", json!({})).await.is_err(), "a cancelled session is not cancelled twice");
    let gone = t.post_pub("/book", json!({"service": pilates.to_string(), "start_time": rfc(at("10:00")), "name": "Eli", "email": "eli@example.test"})).await;
    assert!(gone.is_err(), "a cancelled session is not offered: {gone:?}");
    let slots = t.get_pub(&format!("/slots?service={pilates}&from={day}&to={day}&time_zone=Asia/Kolkata")).await;
    assert!(!all_starts(&slots).contains(&rfc(at("10:00"))));

    // ───────────── moving a session moves every seat, half an hour onto its own old time ─────────────
    let s2 = schedule(asha, at("12:00"), json!({"capacity": 2, "resource": one.to_string()})).await;
    let key = t.get("BookingSession", s2).await["session_key"].as_str().unwrap().to_string();
    let (eve, _) = book(at("12:00"), "Eve".to_string(), false).await;
    let (fay, _) = book(at("12:00"), "Fay".to_string(), false).await;
    let (gus, _) = book(at("12:00"), "Gus".to_string(), true).await;
    t.maintain(Utc::now()).await;
    let gus_mails = t.mails_to("gus@example.test").await.len();
    let out = t.act(&manager, "BookingSession", s2, "move", json!({"start_time": rfc(at("12:30"))})).await;
    assert_eq!(out["moved"], json!(2));
    for b in [eve, fay, gus] {
        let b = t.get("Booking", b).await;
        assert_eq!((b["start_time"].clone(), b["end_time"].clone(), b["session_key"].clone()), (json!(rfc(at("12:30"))), json!(rfc(at("13:30"))), json!(key)));
    }
    assert_eq!(t.get("Booking", eve).await["block_start"], json!(rfc(at("12:30"))));
    assert_eq!(t.get("BookingSession", s2).await["start_time"], json!(rfc(at("12:30"))));
    t.maintain(Utc::now()).await;
    for email in ["eve@example.test", "fay@example.test"] {
        assert_eq!(subjects_of(&t, email).await.iter().filter(|s| s.starts_with("Booking moved")).count(), 1, "{email}");
    }
    assert_eq!(t.mails_to("gus@example.test").await.len(), gus_mails, "the waitlist place moves silently");

    // ───────────── refused moves change nothing ─────────────
    let snapshot = || async {
        let mut rows = vec![t.get("BookingSession", s2).await];
        for b in [eve, fay, gus] {
            rows.push(t.get("Booking", b).await);
        }
        let f = |r: &Doc, k: &str| r.get(k).cloned().unwrap_or_default();
        rows.iter().map(|r| (f(r, "staff"), f(r, "start_time"), f(r, "resource"), f(r, "notice_version"))).collect::<Vec<_>>()
    };
    let before = snapshot().await;
    t.insert(&manager, "Booking", json!({"service": facial.to_string(), "staff": asha.to_string(), "start_time": rfc(at("15:00")), "guest_name": "Hal"})).await;
    let onto = t.action(&manager, "BookingSession", s2, "move", json!({"start_time": rfc(at("15:00"))})).await.unwrap_err();
    assert!(matches!(onto, Error::Conflict(_)), "onto another booking: {onto:?}");
    t.insert(&manager, "StaffTimeOff", json!({"staff": asha.to_string(), "from_time": rfc(at("16:00")), "to_time": rfc(at("17:00"))})).await;
    assert_eq!(refused_field(&t.action(&manager, "BookingSession", s2, "move", json!({"start_time": rfc(at("16:00"))})).await.unwrap_err()), "start_time");
    assert_eq!(refused_field(&t.action(&manager, "BookingSession", s2, "move", json!({"start_time": rfc(at("20:00"))})).await.unwrap_err()), "start_time");
    let past = rfc(Utc::now() - Duration::days(1));
    assert_eq!(refused_field(&t.action(&manager, "BookingSession", s2, "move", json!({"start_time": past})).await.unwrap_err()), "start_time");
    assert_eq!(snapshot().await, before, "session and seats exactly as before");

    // ───────────── another teacher and room go to every seat; a taken room refuses ─────────────
    let out =
        t.act(&manager, "BookingSession", s2, "move", json!({"start_time": rfc(at("12:30")), "staff": ben.to_string(), "resource": two.to_string()})).await;
    assert_eq!(out["moved"], json!(2));
    for b in [eve, fay] {
        let b = t.get("Booking", b).await;
        assert_eq!((b["staff"].clone(), b["staff_name"].clone(), b["resource"].clone()), (json!(ben.to_string()), json!("Ben"), json!(two.to_string())));
    }
    schedule(asha, at("14:00"), json!({"resource": one.to_string()})).await;
    let before = snapshot().await;
    let taken = t.action(&manager, "BookingSession", s2, "move", json!({"start_time": rfc(at("14:00")), "resource": one.to_string()})).await.unwrap_err();
    assert!(matches!(taken, Error::Conflict(_)), "Room 1 is held by Asha's 14:00: {taken:?}");
    assert_eq!(snapshot().await, before);
    let out = t.act(&manager, "BookingSession", s2, "move", json!({"start_time": rfc(at("12:30"))})).await;
    assert_eq!(out["moved"], json!(0), "where it is: nothing changes");
    assert_eq!(snapshot().await, before, "and nobody is told");

    // ───────────── a guest cancelling while the session is cancelled: cancelled once ─────────────
    let mut rounds = Vec::new();
    for i in 0..10i64 {
        let start = local(ist, day + Duration::days(1 + i / 8), &format!("{:02}:00", 9 + i % 8));
        let session = schedule(ben, start, json!({})).await;
        let (b, token) = book(start, format!("Racer{i}"), false).await;
        rounds.push((session, b, token, format!("racer{i}@example.test")));
    }
    t.maintain(Utc::now()).await;
    for (session, b, token, _) in &rounds {
        let path = format!("/manage/{token}/cancel");
        let guest = t.site("POST", &path, Some(json!({"reason": "Cannot come"})));
        let business = t.action(&manager, "BookingSession", *session, "cancel_session", json!({"reason": "Closed"}));
        let (guest, business) = tokio::join!(guest, business);
        assert!(done_or_already(&guest), "{guest:?}");
        assert!(business.is_ok(), "{business:?}");
        assert_eq!(t.get("Booking", *b).await["status"], json!("Cancelled"));
    }
    t.maintain(Utc::now()).await;
    for (_, _, _, email) in &rounds {
        assert_eq!(cancels(&subjects_of(&t, email).await), 1, "{email}: one cancellation mail");
    }

    // ───────────── repeat schedules the weeks, whole or nothing ─────────────
    let s4 = schedule(ben, at("17:00"), json!({})).await;
    t.insert(
        &manager,
        "Booking",
        json!({"service": facial.to_string(), "staff": ben.to_string(), "start_time": rfc(at("17:00") + Duration::days(14)), "guest_name": "Ivy"}),
    )
    .await;
    let sessions = || t.scalar("select count(*) from e_booking_session where tenant_id = $1 and status = 'Scheduled' and $2::uuid is null", None);
    let count = sessions().await;
    let whole = t.action(&manager, "BookingSession", s4, "repeat", json!({"every": "week", "count": 4})).await.unwrap_err();
    assert!(messages(&whole).contains(&(day + Duration::days(14)).to_string()), "names the date: {whole:?}");
    assert_eq!(sessions().await, count, "nothing scheduled");
    let out = t.act(&manager, "BookingSession", s4, "repeat", json!({"every": "week", "count": 4, "skip_conflicts": "Yes"})).await;
    assert_eq!((out["scheduled"].as_array().unwrap().len(), out["skipped"].as_array().unwrap().len()), (2, 1), "{out}");
    assert_eq!(sessions().await, count + 2);
    let series = t.get("BookingSession", s4).await["series"].clone();
    assert!(series.is_string());
    let later: Uuid = out["scheduled"][0]["id"].as_str().unwrap().parse().unwrap();
    assert_eq!(t.get("BookingSession", later).await["series"], series);

    // ───────────── the same key answers once ─────────────
    let s5 = schedule(asha, at("09:00") + Duration::days(20), json!({})).await;
    let inv = || {
        ferrum_kernel::capability::Invocation::new("bookings.booking_session.cancel_session", json!({"id": s5, "params": {"reason": "Once"}})).key("close-s5")
    };
    let first = t.k.invoke(&manager, inv()).await.expect("cancelled");
    let again = t.k.invoke(&manager, inv()).await.expect("answered");
    assert!(!first.repeated && again.repeated);
    assert_eq!(again.result, first.result);

    // ───────────── only a manager; the catalog lists the three with their contracts ─────────────
    let ben_user = t.user("ben@pilates.test", &["Bookings User"]).await;
    let s6 = schedule(ben, at("09:00") + Duration::days(21), json!({})).await;
    for (name, params) in [
        ("cancel_session", json!({})),
        ("move", json!({"start_time": rfc(at("10:00") + Duration::days(21))})),
        ("repeat", json!({"every": "week", "count": 2})),
    ] {
        assert!(t.action(&ben_user, "BookingSession", s6, name, params).await.is_err(), "{name}");
        let cap = t.k.capability(&manager, &format!("bookings.booking_session.{name}")).expect(name);
        assert_eq!(serde_json::to_value(cap.effect).unwrap(), json!("transactional_action"), "{name}");
        assert!(!cap.completion.is_empty(), "{name}");
    }
    assert_eq!(t.get("BookingSession", s6).await["status"], json!("Scheduled"));
}

async fn subjects_of(t: &T, email: &str) -> Vec<String> {
    t.mails_to(email).await.iter().map(|m| m["subject"].as_str().unwrap_or_default().to_string()).collect()
}

/// A guest's request that either did it or found it done.
fn done_or_already(r: &Result<(u16, Value), Error>) -> bool {
    match r {
        Ok((status, _)) => *status == 200,
        Err(e) => messages(e).contains("already"),
    }
}

#[test]
fn locations_end_to_end() {
    run(locations());
}

/// Each place with its own people, rooms, services and opening days: a booking is at one location, with only that
/// location's staff and rooms; a workspace without locations is as before.
async fn locations() {
    let t = boot("places", &[]).await;
    let a = t.admin.clone();
    let ist: Tz = "Asia/Kolkata".parse().unwrap();
    let d = Utc::now().with_timezone(&ist).date_naive() + Duration::days(3);
    let at = |day: NaiveDate, hhmm: &str| local(ist, day, hhmm);
    let every: Vec<Value> = WEEK.iter().map(|w| json!({"weekday": w, "start_time": "09:00", "end_time": "18:00"})).collect();
    let manager = t.user("manager@places.test", &["Bookings Manager"]).await;
    t.insert(
        &manager,
        "BookingSettings",
        json!({"public_page": true, "min_notice_minutes": 0, "max_advance_days": 60, "slot_interval_minutes": 60, "approval_required": false}),
    )
    .await;
    let person = |name: &str, extra: Value| {
        let mut v = json!({"display_name": name, "email": format!("{}@places.test", name.to_lowercase()), "time_zone": "Asia/Kolkata", "working_hours": every});
        v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        v
    };
    let chen = uid(&t.insert(&manager, "BookingStaff", person("Chen", json!({}))).await);
    let massage = uid(&t
        .insert(&manager, "BookingService", json!({"service_name": "Massage", "duration_minutes": 60, "price": "0", "staff": [{"staff": chen.to_string()}]}))
        .await);
    let book = |body: Value| {
        let t = &t;
        async move {
            let v = t.post_pub("/book", body).await?;
            Ok::<Doc, Error>(t.find_one("Booking", json!({"number": v["booking"]["number"]})).await)
        }
    };
    let guest = |svc: Uuid, start: DateTime<Utc>, extra: Value| {
        let mut v = json!({"service": svc.to_string(), "start_time": rfc(start), "name": "Guest", "email": "guest@example.test"});
        v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        v
    };

    // ───────────── without locations nothing changes ─────────────
    assert_eq!(t.get_pub("/services").await["locations"], json!([]));
    let plain = book(guest(massage, at(d, "09:00"), json!({}))).await.expect("booked");
    assert!(plain["booking_location"].is_null());

    // ───────────── a location's own people ─────────────
    let place = |name: &str, extra: Value| {
        let mut v = json!({"location_name": name, "address": format!("1 {name} Road")});
        v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        v
    };
    let north = uid(&t.insert(&manager, "BookingLocation", place("North", json!({"time_zone": "Asia/Kolkata"}))).await);
    let south = uid(&t.insert(&manager, "BookingLocation", place("South", json!({}))).await);
    let bad = t.k.insert(&manager, "BookingLocation", obj(place("West", json!({"time_zone": "Mars/Base"})))).await.unwrap_err();
    assert_eq!(refused_field(&bad), "time_zone");
    let asha = uid(&t.insert(&manager, "BookingStaff", person("Asha", json!({"location": north.to_string()}))).await);
    let ben = uid(&t.insert(&manager, "BookingStaff", person("Ben", json!({"location": south.to_string()}))).await);
    t.update(
        &manager,
        "BookingService",
        massage,
        json!({"staff": [{"staff": asha.to_string()}, {"staff": ben.to_string()}, {"staff": chen.to_string()}],
               "locations": [{"location": north.to_string()}, {"location": south.to_string()}]}),
    )
    .await;
    let listing = t.get_pub("/services").await;
    assert_eq!(listing["locations"].as_array().unwrap().len(), 2);
    let svc = listing["services"].as_array().unwrap().iter().find(|s| s["name"] == json!("Massage")).unwrap().clone();
    assert_eq!(svc["locations"].as_array().unwrap().len(), 2);
    assert!(svc["staff"].as_array().unwrap().iter().any(|s| s["location"] == json!(north.to_string())));
    let slots_at = |svc: Uuid, day: NaiveDate, loc: Uuid| {
        let t = &t;
        async move { t.get_pub(&format!("/slots?service={svc}&from={day}&to={day}&time_zone=Asia/Kolkata&location={loc}")).await }
    };
    let north_slots = slots_at(massage, d + Duration::days(1), north).await;
    assert!(!times_for(&north_slots, &asha.to_string()).is_empty() && !times_for(&north_slots, &chen.to_string()).is_empty());
    assert!(times_for(&north_slots, &ben.to_string()).is_empty(), "Ben works at South");
    for i in 0..20i64 {
        let day = d + Duration::days(1 + i / 18);
        let start = at(day, &format!("{:02}:00", 9 + (i % 18) / 2));
        let b = book(guest(massage, start, json!({"location": north.to_string()}))).await.expect("booked at North");
        assert_ne!(b["staff"], json!(ben.to_string()), "booking {i} at North went to Ben");
        assert_eq!((b["booking_location"].clone(), b["location"].clone()), (json!(north.to_string()), json!("1 North Road")), "the location's address");
    }
    let wrong = book(guest(massage, at(d + Duration::days(3), "10:00"), json!({"location": north.to_string(), "staff": ben.to_string()}))).await.unwrap_err();
    assert_eq!(refused_field(&wrong), "staff", "Ben does not work at North");

    // ───────────── chosen when there are two, filled in when there is one ─────────────
    let ask = book(guest(massage, at(d + Duration::days(3), "11:00"), json!({}))).await.unwrap_err();
    assert_eq!((refused_field(&ask), messages(&ask).contains("choose a location")), ("location".to_string(), true));
    let bens = book(guest(massage, at(d + Duration::days(3), "11:00"), json!({"staff": ben.to_string()}))).await.expect("Ben's own location");
    assert_eq!(bens["booking_location"], json!(south.to_string()));
    let facial = uid(&t
        .insert(
            &manager,
            "BookingService",
            json!({"service_name": "Facial", "duration_minutes": 60, "price": "0", "location_details": "Suite 4",
                   "staff": [{"staff": asha.to_string()}, {"staff": ben.to_string()}], "locations": [{"location": south.to_string()}]}),
        )
        .await);
    let one = book(guest(facial, at(d + Duration::days(3), "12:00"), json!({}))).await.expect("the only location");
    assert_eq!((one["booking_location"].clone(), one["staff"].clone()), (json!(south.to_string()), json!(ben.to_string())));
    assert_eq!(one["location"], json!("Suite 4"), "a service with an address of its own keeps it");

    // ───────────── offered only where it says ─────────────
    let elsewhere = book(guest(facial, at(d + Duration::days(3), "13:00"), json!({"location": north.to_string()}))).await.unwrap_err();
    assert_eq!(refused_field(&elsewhere), "location");

    // ───────────── a room belongs to its location ─────────────
    let steam = uid(&t.insert(&manager, "BookingResource", json!({"resource_name": "Steam Room", "capacity": 1, "location": south.to_string()})).await);
    let sauna = uid(&t
        .insert(
            &manager,
            "BookingService",
            json!({"service_name": "Steam", "duration_minutes": 60, "price": "0", "staff": [{"staff": chen.to_string()}], "resources": [{"resource": steam.to_string()}]}),
        )
        .await);
    let day4 = d + Duration::days(4);
    assert!(all_starts(&slots_at(sauna, day4, north).await).is_empty(), "North has no steam room");
    let north_steam = book(guest(sauna, at(day4, "10:00"), json!({"location": north.to_string()}))).await;
    assert!(north_steam.is_err(), "{north_steam:?}");
    let south_steam = book(guest(sauna, at(day4, "10:00"), json!({"location": south.to_string()}))).await.expect("South has it");
    assert_eq!(south_steam["resource"], json!(steam.to_string()));

    // ───────────── a location's opening days ─────────────
    let day5 = d + Duration::days(5);
    let at_north = book(guest(massage, at(day5, "10:00"), json!({"location": north.to_string(), "staff": asha.to_string()}))).await.expect("booked");
    let at_south = book(guest(massage, at(day5, "10:00"), json!({"location": south.to_string(), "staff": ben.to_string()}))).await.expect("booked");
    let h = json!([["09:00", "18:00"]]);
    t.k.put_logic_calendar(
        &a,
        "north",
        &json!({"zone": "Asia/Kolkata", "weekends": [], "holidays": [day5.to_string()],
                "hours": {"mon": h, "tue": h, "wed": h, "thu": h, "fri": h, "sat": h, "sun": h}, "exceptions": {}}),
    )
    .await
    .unwrap();
    t.update(&manager, "BookingLocation", north, json!({"calendar": "north"})).await;
    assert!(all_starts(&slots_at(massage, day5, north).await).is_empty(), "North is closed that day");
    assert!(!all_starts(&slots_at(massage, day5, south).await).is_empty(), "South is open");
    t.maintain(Utc::now()).await;
    assert_eq!(t.get("Booking", uid(&at_north)).await["closed_clash"], json!(true));
    assert_eq!(t.get("Booking", uid(&at_south)).await["closed_clash"], json!(false));

    // ───────────── moved and promoted bookings stay at their location ─────────────
    let moved = t.act(&manager, "Booking", uid(&at_south), "reschedule", json!({"start_time": rfc(at(day5, "15:00"))})).await;
    assert_eq!(moved["booking_location"], json!(south.to_string()));
    let edit = t.k.update(&manager, "Booking", uid(&at_south), obj(json!({"booking_location": north.to_string()})), None).await.unwrap_err();
    assert_eq!(refused_field(&edit), "booking_location", "a booking does not change place by an edit");
    let yoga = uid(&t
        .insert(
            &manager,
            "BookingService",
            json!({"service_name": "Yoga", "duration_minutes": 60, "capacity": 2, "price": "0", "staff": [{"staff": chen.to_string()}]}),
        )
        .await);
    let day6 = d + Duration::days(6);
    let first = book(guest(yoga, at(day6, "16:00"), json!({"location": south.to_string(), "seats": 2}))).await.expect("seats");
    let waiting = book(guest(yoga, at(day6, "16:00"), json!({"location": south.to_string(), "waitlist": true}))).await.expect("waitlisted");
    assert_eq!(waiting["status"], json!("Waitlisted"));
    t.act(&manager, "Booking", uid(&first), "cancel_booking", json!({})).await;
    let promoted = t.get("Booking", uid(&waiting)).await;
    assert_eq!((promoted["status"].clone(), promoted["booking_location"].clone()), (json!("Confirmed"), json!(south.to_string())));

    // ───────────── a class session is at a location, offered only there ─────────────
    let day7 = d + Duration::days(7);
    let ses = t
        .insert(
            &manager,
            "BookingSession",
            json!({"service": yoga.to_string(), "staff": chen.to_string(), "start_time": rfc(at(day7, "12:00")), "booking_location": north.to_string()}),
        )
        .await;
    assert_eq!(ses["booking_location"], json!(north.to_string()));
    let north_yoga = slots_at(yoga, day7, north).await;
    assert!(all_starts(&north_yoga).contains(&rfc(at(day7, "12:00"))));
    assert!(!all_starts(&slots_at(yoga, day7, south).await).contains(&rfc(at(day7, "12:00"))), "the North session holds Chen's time at South");
    let away =
        t.k.insert(
            &manager,
            "BookingSession",
            obj(json!({"service": yoga.to_string(), "staff": ben.to_string(), "start_time": rfc(at(day7, "15:00")), "booking_location": north.to_string()})),
        )
        .await;
    assert!(away.is_err(), "Ben does not give Yoga or work at North: {away:?}");

    // ───────────── an inactive location is not offered, and its bookings stay ─────────────
    t.update(&manager, "BookingLocation", south, json!({"active": false})).await;
    assert_eq!(t.get_pub("/services").await["locations"].as_array().unwrap().len(), 1);
    let closed = book(guest(massage, at(d + Duration::days(8), "10:00"), json!({"location": south.to_string()}))).await.unwrap_err();
    assert_eq!(refused_field(&closed), "location");
    let kept = t.get("Booking", uid(&bens)).await;
    assert_eq!((kept["status"].clone(), kept["booking_location"].clone()), (json!("Confirmed"), json!(south.to_string())));

    // ───────────── only a manager; find_slots in the catalog ─────────────
    let asha_user = t.user("asha@places.test", &["Bookings User"]).await;
    assert!(t.k.insert(&asha_user, "BookingLocation", obj(place("East", json!({})))).await.is_err());
    assert!(t.k.update(&asha_user, "BookingStaff", asha, obj(json!({"location": south.to_string()})), None).await.is_err());
    let cap = t.k.capability(&manager, "bookings.booking_service.find_slots").expect("find_slots");
    assert_eq!(serde_json::to_value(cap.effect).unwrap(), json!("query"));
    let found = t
        .act(&manager, "BookingService", massage, "find_slots", json!({"from": day4.to_string(), "to": day4.to_string(), "location": north.to_string()}))
        .await;
    assert!(times_for(&found, &ben.to_string()).is_empty() && !times_for(&found, &asha.to_string()).is_empty());
}

#[test]
fn a_report_refuses_grouping_by_a_field_the_caller_cannot_read() {
    run(report_readability());
}

/// A report groups, defaults and shows columns only by fields the caller may read (S9 K0-7): a grouping by a hidden
/// field is refused, a hidden default falls back to the next readable grouping, and a column of a hidden field is left
/// out with its values.
async fn report_readability() {
    let t = boot("readable", &[]).await;
    let a = t.admin.clone();
    let ist: Tz = "Asia/Kolkata".parse().unwrap();
    let day = Utc::now().with_timezone(&ist).date_naive() + Duration::days(2);
    let every: Vec<Value> = WEEK.iter().map(|d| json!({"weekday": d, "start_time": "09:00", "end_time": "18:00"})).collect();
    t.insert(&a, "BookingSettings", json!({"public_page": true, "min_notice_minutes": 0, "max_advance_days": 60, "slot_interval_minutes": 60})).await;
    let staff =
        t.insert(&a, "BookingStaff", json!({"display_name": "Noor", "email": "noor@readable.test", "time_zone": "Asia/Kolkata", "working_hours": every})).await;
    let svc = uid(&t.insert(&a, "BookingService", json!({"service_name": "Visit", "duration_minutes": 60, "staff": [{"staff": sid(&staff)}]})).await);
    t.book(json!({"service": svc.to_string(), "start_time": rfc(local(ist, day, "10:00")), "name": "Guest", "email": "g@example.test"})).await.unwrap();
    // A role that reads bookings but not who booked from where, what they were for, or what they cost.
    let rule = ferrum_meta::PermissionDef {
        entity: "Booking".into(),
        read: true,
        hide: vec!["source".into(), "service_name".into(), "amount".into()],
        ..Default::default()
    };
    t.k.set_role_permission(&a, "Booking Viewer", &rule).await.unwrap();
    let viewer = t.user("viewer@readable.test", &["Booking Viewer"]).await;
    let range = [("from_date", day.to_string()), ("to_date", day.to_string())];
    let run = |ctx: &Ctx, name: &'static str, group: Option<&'static str>| {
        let (t, ctx, range) = (&t, ctx.clone(), range.clone());
        async move {
            let mut p: HashMap<String, String> = range.iter().map(|(k, v)| (k.to_string(), v.clone())).collect();
            if let Some(g) = group {
                p.insert("group_by".into(), g.into());
            }
            ferrum_domain::reports::run(&t.k, &ctx, name, &p).await
        }
    };

    // ───────────── a grouping by a field the caller cannot read is refused ─────────────
    let refused = run(&viewer, "bookings_summary", Some("Source")).await.unwrap_err();
    assert_eq!(refused.code(), "forbidden", "{refused:?}");
    assert!(run(&viewer, "bookings_attendance", Some("Service")).await.is_err());
    assert!(run(&viewer, "bookings_summary", Some("Staff")).await.is_ok(), "a field they read");
    assert!(run(&a, "bookings_summary", Some("Source")).await.is_ok(), "the administrator reads it");

    // ───────────── a default the caller cannot read falls back to a readable grouping ─────────────
    let mine = run(&viewer, "bookings_summary", None).await.unwrap();
    assert_eq!(mine["meta"]["group_by"], json!("Staff"), "Service is hidden: the next grouping they read");
    assert_eq!(run(&a, "bookings_summary", None).await.unwrap()["meta"]["group_by"], json!("Service"));

    // ───────────── a column of a hidden field is left out, with its values ─────────────
    let names = |v: &Value| v["columns"].as_array().unwrap().iter().map(|c| c["name"].as_str().unwrap().to_string()).collect::<Vec<_>>();
    assert!(!names(&mine).contains(&"amount".to_string()), "{:?}", names(&mine));
    assert!(mine["rows"].as_array().unwrap().iter().all(|r| r.get("amount").is_none()) && mine["totals"].get("amount").is_none(), "{mine}");
    let full = run(&a, "bookings_summary", None).await.unwrap();
    assert!(names(&full).contains(&"amount".to_string()) && full["rows"][0].get("amount").is_some());
}

/// `ctx`'s person at a screen, as the server makes one for the browser's session cookie: what a decision only a person
/// makes asks for (connecting a text channel, allowing other sites).
async fn at_screen(k: &Kernel, ctx: &Ctx) -> Ctx {
    use ferrum_kernel::zones::{Credential, Entry, Placed, Zones};
    let entry = Arc::new(Entry { zones: Arc::new(Zones::default()), placed: Placed::Nowhere, address: "10.1.2.3".into(), credential: Credential::Cookie });
    k.request_ctx_as(ctx.tenant, ctx.user, None, ctx.request_id.clone(), &entry, true).await.expect("at a screen")
}

/// Every job due, taking only rows no other runner holds.
async fn run_jobs(k: &Kernel) {
    for _ in 0..20 {
        let mut tx = k.db.system_tx().await.expect("tx");
        sqlx::query("update job set run_at = now() where id in (select id from job where status = 'queued' and run_at > now() for update skip locked)")
            .execute(&mut *tx)
            .await
            .expect("jobs due");
        tx.commit().await.expect("commit");
        if k.run_jobs_once(4).await.unwrap_or(0) == 0 {
            break;
        }
    }
}

#[test]
fn a_reminder_goes_by_text_when_the_guest_gave_a_number_end_to_end() {
    run(a_reminder_goes_by_text_when_the_guest_gave_a_number());
}

/// S2-B1: a guest who gave a number gets their reminder by text as well as by email, through the workspace's text
/// channel (here the Telecom app's simulator), once; a guest who gave none gets the email alone.
async fn a_reminder_goes_by_text_when_the_guest_gave_a_number() {
    ferrum_kernel::env::set(HashMap::from([("FERRUM_TELECOM_SIMULATOR_OPEN".to_string(), Some("true".to_string()))]));
    let t = boot("texts", &["telecom", "comms", "bookings_comms"]).await;
    let a = t.admin.clone();
    // The simulator becomes the text channel: by Telecom's upkeep where it is open, else by the administrator.
    ferrum_app_telecom::maintenance(&t.k, t.tenant).await.expect("Telecom's upkeep");
    run_jobs(&t.k).await;
    let text_on = || async { t.k.message_channels(&a).await.unwrap().iter().any(|c| c["kind"] == "text" && c["enabled"] == true) };
    if !text_on().await {
        let account = t.k.list(&a, "TelecomAccount", &Default::default()).await.expect("accounts").rows.first().cloned().expect("Telecom's account");
        let screen = at_screen(&t.k, &a).await;
        t.k.run_action(&screen, "TelecomAccount", uid(&account), "connect_channels", json!({"kinds": "text"})).await.expect("connected");
        run_jobs(&t.k).await;
    }
    assert!(text_on().await, "the simulator serves the text channel");
    let ist: Tz = "Asia/Kolkata".parse().unwrap();
    let day = Utc::now().with_timezone(&ist).date_naive() + Duration::days(3);
    t.insert(
        &a,
        "BookingSettings",
        json!({"public_page": true, "min_notice_minutes": 0, "max_advance_days": 60, "slot_interval_minutes": 60, "reminders": [{"minutes_before": 60}]}),
    )
    .await;
    let every: Vec<Value> = WEEK.iter().map(|d| json!({"weekday": d, "start_time": "09:00", "end_time": "18:00"})).collect();
    let staff =
        t.insert(&a, "BookingStaff", json!({"display_name": "Noor", "email": "noor@texts.test", "time_zone": "Asia/Kolkata", "working_hours": every})).await;
    let svc = uid(&t.insert(&a, "BookingService", json!({"service_name": "Visit", "duration_minutes": 60, "staff": [{"staff": sid(&staff)}]})).await);
    let book = |hhmm: &'static str, extra: Value| {
        let t = &t;
        async move {
            let mut body = json!({"service": svc.to_string(), "start_time": rfc(local(ist, day, hhmm)), "name": "Ravi Kumar", "email": "ravi@example.test"});
            for (k, v) in extra.as_object().cloned().unwrap_or_default() {
                body[k] = v;
            }
            let v = t.book(body).await.expect("booked");
            uid(&t.find_one("Booking", json!({"number": v["booking"]["number"]})).await)
        }
    };
    let with_number = book("10:00", json!({"phone": "+91 98200 12345"})).await;
    let without = book("12:00", json!({"email": "mira@example.test"})).await;
    let texts = "select template || '/' || channel || '/' || state from message_send where tenant_id = $1 and channel = 'text' and record_id = $2";
    let claims = "select channel from bookings_notice where tenant_id = $1 and booking_id = $2 and kind = 'reminder'";
    for _ in 0..2 {
        t.maintain(local(ist, day, "10:00") - Duration::minutes(59)).await;
    }
    assert_eq!(t.texts(texts, Some(with_number)).await, ["bookings.guest_reminder/text/queued"], "one text, once");
    assert_eq!(t.texts(claims, Some(with_number)).await, ["email+text"]);
    let body: String = {
        let mut tx = t.k.db.tenant_tx(t.tenant).await.unwrap();
        // What goes out, held on the send until the channel has it; to the number in international form.
        let b = sqlx::query_scalar(
            "select (pending->'message'->>'text') || ' to ' || recipient from message_send where tenant_id = $1 and channel = 'text' and record_id = $2",
        )
        .bind(t.tenant)
        .bind(with_number)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
        b
    };
    assert!(body.starts_with("Reminder: Visit, ") && body.contains("View, move or cancel: ") && body.ends_with(" to +919820012345"), "{body}");
    t.maintain(local(ist, day, "12:00") - Duration::minutes(59)).await;
    assert!(t.texts(texts, Some(without)).await.is_empty(), "no number, no text");
    assert_eq!(t.texts(claims, Some(without)).await, ["email"]);
}

#[test]
fn the_booking_page_for_customers_end_to_end() {
    run(the_booking_page_for_customers());
}

/// S4-B1: every customer of the portal holds Booking Guest without being given it, and reaches through it only the
/// bookings made with their own address, without the staff's side of them; cancelling there keeps to the guest window
/// as the guest's link does, while staff cancel at any time. Allow Embedding keeps the workspace's Embedding for the
/// booking page alone; the brand the settings name reaches the page.
async fn the_booking_page_for_customers() {
    let t = boot("guests", &[]).await;
    let a = at_screen(&t.k, &t.admin).await;
    let ist: Tz = "Asia/Kolkata".parse().unwrap();
    let day = Utc::now().with_timezone(&ist).date_naive() + Duration::days(3);
    let settings =
        uid(&t.insert(&a, "BookingSettings", json!({"public_page": true, "min_notice_minutes": 0, "max_advance_days": 60, "slot_interval_minutes": 60})).await);
    let every: Vec<Value> = WEEK.iter().map(|d| json!({"weekday": d, "start_time": "09:00", "end_time": "18:00"})).collect();
    let staff =
        t.insert(&a, "BookingStaff", json!({"display_name": "Noor", "email": "noor@guests.test", "time_zone": "Asia/Kolkata", "working_hours": every})).await;
    let service = |name: &'static str, window: i64| {
        let (t, a, staff) = (&t, &a, &staff);
        async move {
            uid(&t
                .insert(
                    a,
                    "BookingService",
                    json!({"service_name": name, "duration_minutes": 60, "cancellation_window_hours": window, "staff": [{"staff": sid(staff)}]}),
                )
                .await)
        }
    };
    // Cancelled online until the start; and up to a year before it, so three days ahead is inside the window.
    let (open, strict) = (service("Open", 0).await, service("Strict", 8760).await);
    let book = |svc: Uuid, hhmm: &'static str, email: &'static str| {
        let t = &t;
        async move {
            let v =
                t.book(json!({"service": svc.to_string(), "start_time": rfc(local(ist, day, hhmm)), "name": "A guest", "email": email})).await.expect("booked");
            uid(&t.find_one("Booking", json!({"number": v["booking"]["number"]})).await)
        }
    };
    let ann_open = book(open, "09:00", "ann@example.test").await;
    let ann_strict = book(strict, "11:00", "ann@example.test").await;
    let bea = book(open, "13:00", "bea@example.test").await;
    // Portal people given no role at all.
    let portal = |email: &'static str| {
        let (t, a) = (&t, &a);
        async move {
            let id = t.k.create_user(a, email, email, None, &[], false).await.expect("user");
            t.k.set_user_kind(a, id, "portal").await.expect("a portal person");
            let version = t.k.token_version(t.tenant, id).await.expect("token version");
            t.k.load_ctx(t.tenant, id, Some(version), "guests".into()).await.expect("ctx")
        }
    };
    let (ann, cy) = (portal("ann@example.test").await, portal("cy@example.test").await);

    // ───────────── guest_sees_only_own_bookings ─────────────
    let mine = t.list(&ann, "Booking", json!([])).await.expect("her bookings");
    let mut ids: Vec<Uuid> = mine.iter().map(uid).collect();
    ids.sort();
    let mut want = vec![ann_open, ann_strict];
    want.sort();
    assert_eq!(ids, want, "her own two");
    assert!(mine.iter().all(|b| b.get("staff_email").is_none_or(Value::is_null) && b.get("notes").is_none_or(Value::is_null)), "{mine:?}");
    assert!(matches!(t.k.get(&ann, "Booking", bea, false).await, Err(Error::NotFound(_) | Error::Forbidden(_))), "another guest's booking");
    assert!(t.list(&cy, "Booking", json!([])).await.expect("none").is_empty(), "a customer with no bookings sees none");
    assert!(!t.list(&ann, "BookingService", json!([])).await.expect("services").is_empty(), "the services, to read");
    assert!(t.k.update(&ann, "Booking", ann_open, obj(json!({"guest_name": "Someone else"})), None).await.is_err(), "nothing to write");

    // ───────────── guest_cancel_respects_window ─────────────
    let e = t.action(&ann, "Booking", ann_strict, "cancel_booking", json!({})).await.unwrap_err();
    assert!(messages(&e).contains("can no longer be cancelled online"), "{}", messages(&e));
    assert!(t.action(&ann, "Booking", bea, "cancel_booking", json!({})).await.is_err(), "another guest's booking");
    assert!(t.action(&cy, "Booking", ann_open, "cancel_booking", json!({})).await.is_err(), "not hers");
    t.act(&ann, "Booking", ann_open, "cancel_booking", json!({"reason": "Cannot come"})).await;
    let b = t.get("Booking", ann_open).await;
    assert_eq!((b["status"].clone(), b["cancelled_by"].clone()), (json!("Cancelled"), json!("Guest")));
    t.act(&t.admin, "Booking", ann_strict, "cancel_booking", json!({})).await;
    assert_eq!(t.get("Booking", ann_strict).await["status"], json!("Cancelled"), "staff cancel inside the window");

    // ───────────── allow_embedding_writes_bookings_book ─────────────
    let out = t
        .act(
            &a,
            "BookingSettings",
            settings,
            "allow_embedding",
            json!({"origins": " https://www.partner.example/ \nhttps://Shop.Example:8443\n\nhttps://www.partner.example"}),
        )
        .await;
    assert_eq!(out, json!({"page": "bookings/book", "origins": ["https://www.partner.example", "https://shop.example:8443"]}));
    assert_eq!(t.k.embedders(t.tenant, "bookings/book").await.unwrap(), ["https://www.partner.example", "https://shop.example:8443"]);
    t.act(&a, "BookingSettings", settings, "allow_embedding", json!({"origins": "https://only.example"})).await;
    assert_eq!(t.k.embedders(t.tenant, "bookings/book").await.unwrap(), ["https://only.example"], "a second call replaces");
    for bad in ["http://plain.example", "https://x.example/path", "javascript:alert(1)"] {
        let e = t.action(&a, "BookingSettings", settings, "allow_embedding", json!({"origins": bad})).await.unwrap_err();
        assert!(messages(&e).contains("origins"), "{bad}: {}", messages(&e));
    }
    let staff_user = t.user("asha@guests.test", &["Bookings User"]).await;
    assert!(
        t.action(&staff_user, "BookingSettings", settings, "allow_embedding", json!({"origins": "https://evil.example"})).await.is_err(),
        "not theirs to allow"
    );
    assert!(t.action(&ann, "BookingSettings", settings, "allow_embedding", json!({"origins": "https://evil.example"})).await.is_err(), "nor a customer's");
    assert_eq!(t.k.embedders(t.tenant, "bookings/book").await.unwrap(), ["https://only.example"]);
    t.act(&a, "BookingSettings", settings, "allow_embedding", json!({"origins": ""})).await;
    assert!(t.k.embedders(t.tenant, "bookings/book").await.unwrap().is_empty(), "empty: none");
    t.update(&a, "BookingSettings", settings, json!({"public_page": false})).await;
    assert!(t.action(&a, "BookingSettings", settings, "allow_embedding", json!({"origins": "https://a.example"})).await.is_err(), "a closed page");
    t.update(&a, "BookingSettings", settings, json!({"public_page": true})).await;

    // ───────────── the brand the settings name reaches the page ─────────────
    assert!(t.get_pub("/services").await["brand"].is_null(), "none named");
    let brand = t.insert(&a, "Brand", json!({"brand_name": "Spa look", "primary_color": "#30a67d"})).await;
    t.update(&a, "BookingSettings", settings, json!({"brand": sid(&brand)})).await;
    let page = t.get_pub("/services").await;
    assert_eq!(page["brand"]["name"], json!("Spa look"));
    assert!(page["brand"]["css"].as_str().unwrap().starts_with("/_brand/guests/"), "{}", page["brand"]);
}

#[test]
fn deposits_through_payments_end_to_end() {
    run(deposits_through_payments());
}

/// M3: a facial of 1,000 takes a 30% deposit as a payment of Payments' manual account (a bank transfer a Payments
/// Manager marks received). a_deposit_asked_through_payments_confirms_on_capture, a_dead_event_is_repaired_by_reading_the
/// _payment, cancelled_by_terms_refunds_through_payments, the business's cancellation approved only with Bookings' grant,
/// a_guest_cancels_an_unpaid_booking_while_its_payment_is_closing (its invoice cancelled only once the payment ended),
/// an_unpaid_deposit_releases_its_time, paid_after_the_hold_restores_or_refunds, guest_page_and_mail_show_the_pay_link,
/// old_pending_bookings_are_expired_by_the_upgrade; each payment asked once, each refund once.
async fn deposits_through_payments() {
    let t = boot("pay", &["payments", "bookings_payments", "comms", "bookings_comms"]).await;
    let ist: Tz = "Asia/Kolkata".parse().unwrap();
    let day = Utc::now().with_timezone(&ist).date_naive() + Duration::days(3);
    let at = |hhmm: &str| local(ist, day, hhmm);
    // People who decide on money do it at a screen, having just shown it is them.
    let stepped = |c: Ctx| Ctx { proof: ferrum_kernel::controls::Proof::Person { at: Some(Utc::now()), staff: true }, ..c };
    let a = stepped(at_screen(&t.k, &t.admin).await);
    let inr = t.find_one("Currency", json!({"code": "INR"})).await;
    let cid = uid(&t.insert(&a, "Company", json!({"company_name": "Pay Spa", "abbr": "PS", "default_currency": inr["id"]})).await);
    let bank = t.find_one("Account", json!({"account_name": "Primary Bank", "company": cid.to_string()})).await;
    let account = uid(&t
        .insert(
            &a,
            "PaymentAccount",
            json!({"account_name": "Bank transfer", "company": cid.to_string(), "currency": inr["id"], "capture": "Automatic",
                   "clearing_account": bank["id"], "instructions": "Pay to account 12345"}),
        )
        .await);
    run_jobs(&t.k).await;
    let cashier = stepped(at_screen(&t.k, &t.user("cashier@pay.test", &["Payments Manager"]).await).await);
    let services_group = t.find_one("ItemGroup", json!({"group_name": "Services"})).await;
    let nos = t.find_one("Uom", json!({"uom_name": "Nos"})).await;
    let item = uid(&t
        .insert(
            &a,
            "Item",
            json!({"item_code": "FACIAL", "item_name": "Facial", "item_group": services_group["id"], "stock_uom": nos["id"], "is_stock_item": false}),
        )
        .await);
    let manager = t.user("manager@pay.test", &["Bookings Manager"]).await;
    let settings = uid(&t
        .insert(
            &manager,
            "BookingSettings",
            json!({"company": cid.to_string(), "public_page": true, "min_notice_minutes": 0, "max_advance_days": 60, "slot_interval_minutes": 30,
                   "cancellation_window_hours": 0, "reschedule_window_hours": 0, "bpay_payment_account": account.to_string()}),
        )
        .await);
    let every: Vec<Value> = WEEK.iter().map(|d| json!({"weekday": d, "start_time": "09:00", "end_time": "18:00"})).collect();
    let mira = t
        .insert(&manager, "BookingStaff", json!({"display_name": "Mira", "email": "mira@pay.test", "time_zone": "Asia/Kolkata", "working_hours": every}))
        .await;
    let facial = uid(&t
        .insert(
            &manager,
            "BookingService",
            json!({"service_name": "Facial", "duration_minutes": 60, "price": "1000", "item": item.to_string(), "location_type": "In Person",
                   "staff": [{"staff": sid(&mira)}], "bpay_deposit_percent": "30", "bpay_refund_hours": 48, "bpay_keep_percent": "100"}),
        )
        .await);
    let book = |hhmm: &'static str, email: &'static str| {
        let t = &t;
        async move {
            let v = t.book(json!({"service": facial.to_string(), "start_time": rfc(at(hhmm)), "name": "Guest", "email": email})).await.expect("booked");
            let number = v["booking"]["number"].as_str().unwrap().to_string();
            (uid(&t.find_one("Booking", json!({"number": number})).await), v["booking"].clone(), v["token"].as_str().unwrap().to_string())
        }
    };
    let payment_of = |b: Uuid| {
        let t = &t;
        async move { t.get("Booking", b).await["bpay_payment"].as_str().expect("a payment").parse::<Uuid>().unwrap() }
    };
    let pay = |b: Uuid| {
        let (t, cashier) = (&t, &cashier);
        async move {
            let pi = t.get("Booking", b).await["bpay_payment"].as_str().unwrap().parse::<Uuid>().unwrap();
            t.act(cashier, "PaymentIntent", pi, "mark_received", json!({"amount": "300", "reference": format!("TRF-{b}")})).await;
        }
    };
    // Payments' jobs run (what it records after a capture), then every event is delivered.
    let events = || async {
        run_jobs(&t.k).await;
        while t.k.dispatch_outbox_once().await.expect("events") > 0 {}
    };
    let status = |b: Uuid| {
        let t = &t;
        async move { t.get("Booking", b).await["status"].as_str().unwrap().to_string() }
    };

    // ───────────── a_deposit_asked_through_payments_confirms_on_capture ─────────────
    let (first, view, token) = book("10:00", "asha@example.test").await;
    assert_eq!((view["status"].clone(), view["deposit"]["status"].clone()), (json!("Pending"), json!("Initiated")), "{view}");
    assert_eq!(dec_of(&view["deposit"]["amount"]), "300", "30% of 1,000");
    let pi = payment_of(first).await;
    let p = t.get("PaymentIntent", pi).await;
    let b = t.get("Booking", first).await;
    assert_eq!(
        (dec_of(&p["amount"]), p["source_entity"].clone(), p["source_id"].clone(), p["purpose"].clone(), p["invoice"].clone(), p["requested_by_app"].clone()),
        ("300".to_string(), json!("Booking"), json!(first.to_string()), json!("deposit"), b["sales_invoice"].clone(), json!("bookings"))
    );
    // guest_page_and_mail_show_the_pay_link: the guest's page offers Payments' own page while the deposit is due.
    let page = t.get_pub(&format!("/manage/{token}")).await;
    assert_eq!((page["booking"]["deposit"]["status"].clone(), page["booking"]["deposit"]["payment_url"].clone()), (json!("Initiated"), p["pay_url"].clone()));
    pay(first).await;
    assert_eq!(status(first).await, "Pending", "nothing moves in the payment's own transaction");
    events().await;
    assert_eq!(status(first).await, "Confirmed", "the payment taken confirms the booking");
    events().await;
    t.maintain(Utc::now()).await;
    assert_eq!(status(first).await, "Confirmed");
    assert_eq!(t.get_pub(&format!("/manage/{token}")).await["booking"]["deposit"]["status"], json!("Paid"));

    // ───────────── a_dead_event_is_repaired_by_reading_the_payment ─────────────
    let (second, _, _) = book("11:00", "ben@example.test").await;
    pay(second).await;
    {
        // The event is lost: nobody hears of the payment but upkeep, which reads it.
        let mut tx = t.k.db.system_tx().await.unwrap();
        sqlx::query("delete from outbox where tenant_id = $1 and topic like 'payments.%'").bind(t.tenant).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
    }
    t.maintain(Utc::now()).await;
    assert_eq!(status(second).await, "Confirmed", "upkeep read the payment");

    // ───────────── cancelled_by_terms_refunds_through_payments: two days ahead, all of it, asked once ─────────────
    t.act(&manager, "Booking", first, "cancel_booking", json!({"reason": "Unwell"})).await;
    let b = t.get("Booking", first).await;
    assert_eq!(dec_of(&b["bpay_kept"]), "0");
    let refund: Uuid = b["bpay_refund"].as_str().expect("a refund").parse().unwrap();
    let r = t.get("PaymentRefund", refund).await;
    assert_eq!(
        (r["intent"].clone(), dec_of(&r["amount"]), r["status"].clone()),
        (json!(pi.to_string()), "300".to_string(), json!("Requested")),
        "a person approves a guest's"
    );
    events().await;
    t.maintain(Utc::now()).await;
    let refunds = "select count(*) from e_payment_refund where tenant_id = $1 and intent = $2";
    assert_eq!(t.scalar(refunds, Some(pi)).await, 1, "one refund");

    // ───────────── the business's cancellation: approved by Bookings only with its grant ─────────────
    let business = |b: Uuid| {
        let (t, manager) = (&t, &manager);
        async move {
            t.act(manager, "Booking", b, "cancel_by_business", json!({"reason": "Mira is away"})).await;
            let refund: Uuid = t.get("Booking", b).await["bpay_refund"].as_str().expect("a refund").parse().unwrap();
            t.get("PaymentRefund", refund).await
        }
    };
    let r = business(second).await;
    assert_eq!((dec_of(&r["amount"]), r["status"].clone()), ("300".to_string(), json!("Requested")), "no grant: a person approves");
    let grant = json!({"app": "bookings", "may": "Approve Its Refunds", "account": account.to_string(), "up_to": "1000", "per_day": "5000"});
    t.insert(&a, "PaymentGrant", grant).await;
    let (third, _, _) = book("12:00", "cy@example.test").await;
    pay(third).await;
    events().await;
    let r = business(third).await;
    assert_ne!(r["status"], json!("Requested"), "approved by Bookings within its grant: {r:?}");
    assert_eq!(dec_of(&t.get("Booking", third).await["bpay_kept"]), "0", "the business's cancellation keeps nothing");

    // ───────────── a_guest_cancels_an_unpaid_booking_while_its_payment_is_closing ─────────────
    let (fourth, _, token4) = book("13:00", "dee@example.test").await;
    let invoice4: Uuid = t.get("Booking", fourth).await["sales_invoice"].as_str().unwrap().parse().unwrap();
    t.post_pub(&format!("/manage/{token4}/cancel"), json!({"reason": "Plans changed"})).await.expect("cancelled by the guest");
    assert_eq!(t.get("SalesInvoice", invoice4).await["docstatus"], json!(1), "the invoice waits for the payment to end");
    assert!(t.get("Booking", fourth).await["bpay_refund"].is_null(), "nothing was paid, nothing goes back");
    events().await;
    t.maintain(Utc::now()).await;
    let p4 = t.get("PaymentIntent", payment_of(fourth).await).await;
    assert!(p4["status"] == json!("Voided") || !p4["closing"].is_null(), "{p4:?}");
    if p4["status"] == json!("Voided") {
        assert_eq!(t.get("SalesInvoice", invoice4).await["docstatus"], json!(2), "cancelled once the payment ended");
    }

    // ───────────── an_unpaid_deposit_releases_its_time, then paid_after_the_hold_restores ─────────────
    t.update(&manager, "BookingSettings", settings, json!({"bpay_hold_minutes": 30})).await;
    let (fifth, _, _) = book("14:00", "eve@example.test").await;
    let p5 = t.get("PaymentIntent", payment_of(fifth).await).await;
    assert!(!p5["expires_at"].is_null(), "the page closes no earlier than the hold");
    t.maintain(Utc::now() + Duration::minutes(31)).await;
    assert_eq!(status(fifth).await, "Expired", "the hold ran out: the time goes back");
    pay(fifth).await;
    events().await;
    assert_eq!(status(fifth).await, "Confirmed", "paid late, its time still free: restored");

    // ───────────── old_pending_bookings_are_expired_by_the_upgrade ─────────────
    let (sixth, _, _) = book("15:00", "fay@example.test").await;
    {
        let mut tx = t.k.db.system_tx().await.unwrap();
        sqlx::query("alter table e_booking add column if not exists bpay_payment_request uuid").execute(&mut *tx).await.unwrap();
        sqlx::query("update e_booking set bpay_payment_request = gen_random_uuid(), bpay_payment = null where tenant_id = $1 and id = $2")
            .bind(t.tenant)
            .bind(sixth)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }
    t.maintain(Utc::now()).await;
    assert_eq!(status(sixth).await, "Expired", "a request of before Payments can no longer be paid");
    t.maintain(Utc::now()).await;

    // ───────────── each step asked once, by Bookings ─────────────
    let mut receipts = receipts_of(&t).await;
    receipts.retain(|r| r.1.starts_with("payments.payment_intent."));
    assert!(receipts.iter().all(|r| r.0.as_deref() == Some("bookings")), "{receipts:?}");
    let keys: Vec<&str> = receipts.iter().map(|r| r.2.as_str()).collect();
    let mut unique = keys.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), keys.len(), "no step twice: {keys:?}");
    let payments = "select count(*) from e_payment_intent where tenant_id = $1 and source_id = $2::text";
    for b in [first, second, third, fourth, fifth] {
        assert_eq!(t.scalar(payments, Some(b)).await, 1, "one payment per booking");
    }
}

/// A request of the booking page from a signed-in person (a customer of the portal).
async fn site_as(t: &T, user: &Ctx, method: &str, path: &str, body: Option<Value>) -> Result<(u16, Value), Error> {
    let req = SiteRequest {
        tenant: t.tenant,
        user: Some(user.clone()),
        method: method.into(),
        path: path.into(),
        query: Map::new(),
        headers: Map::new(),
        body: body.map(|b| b.to_string().into_bytes()).unwrap_or_default(),
        client_ip: "10.7.0.1".into(),
    };
    let r = t.site.handle(&t.k, req).await?;
    Ok((r.status, serde_json::from_slice(&r.body).expect("json body")))
}

#[test]
fn packages_and_gift_cards_end_to_end() {
    run(packages_and_gift_cards());
}

/// S3-9: a client pays a booking from the package they hold (ERP's stored value of units) or with a gift card (a money
/// kind), through ERP's operations; a unit comes back when they cancel in time, once. Booking Deposits are installed
/// (for the deposit service), Booking Memberships are not (without_finance_packages_still_work).
async fn packages_and_gift_cards() {
    let t = boot("packs", &["payments", "bookings_payments", "comms"]).await;
    let ist: Tz = "Asia/Kolkata".parse().unwrap();
    let day = Utc::now().with_timezone(&ist).date_naive() + Duration::days(3);
    let at = |hhmm: &str| local(ist, day, hhmm);
    let stepped = |c: Ctx| Ctx { proof: ferrum_kernel::controls::Proof::Person { at: Some(Utc::now()), staff: true }, ..c };
    let a = stepped(at_screen(&t.k, &t.admin).await);
    let inr = t.find_one("Currency", json!({"code": "INR"})).await;
    let cid = uid(&t.insert(&a, "Company", json!({"company_name": "Pack Studio", "abbr": "PK", "default_currency": inr["id"]})).await).to_string();
    let account = |name: &'static str| {
        let (t, cid) = (&t, cid.clone());
        async move { t.find_one("Account", json!({"account_name": name, "company": cid})).await["id"].clone() }
    };
    let current = account("Current Liabilities").await;
    let cards =
        t.insert(&a, "Account", json!({"account_name": "Gift Cards", "company": cid, "parent_account": current, "root_type": "Liability"})).await["id"].clone();
    let packs =
        t.insert(&a, "Account", json!({"account_name": "Class Packs", "company": cid, "parent_account": current, "root_type": "Liability"})).await["id"]
            .clone();
    let (income, goodwill) = (account("Other Income").await, account("Administrative Expenses").await);
    // Booking Deposits' payment account, for the one service that takes a deposit.
    let bank = account("Primary Bank").await;
    let pay_account = uid(&t
        .insert(
            &a,
            "PaymentAccount",
            json!({"account_name": "Bank transfer", "company": cid, "currency": inr["id"], "capture": "Automatic", "clearing_account": bank, "instructions": "Pay to account 12345"}),
        )
        .await);
    run_jobs(&t.k).await;
    let services_group = t.find_one("ItemGroup", json!({"group_name": "Services"})).await;
    let nos = t.find_one("Uom", json!({"uom_name": "Nos"})).await;
    let item = |code: &'static str| {
        let (t, a, g, u) = (&t, &a, services_group["id"].clone(), nos["id"].clone());
        async move { uid(&t.insert(a, "Item", json!({"item_code": code, "item_name": code, "item_group": g, "stock_uom": u, "is_stock_item": false})).await) }
    };
    let (class_item, deep_item) = (item("CLASS").await, item("DEEP").await);
    // A kind of units covering the class, held by its customer; a money kind for gift cards.
    let pack = uid(&t
        .insert(
            &a,
            "StoredValueKind",
            json!({"kind_name": "Class pack", "company": cid, "holds": "Units", "unit_name": "class", "items": [{"item": class_item.to_string()}],
                   "held_by": "Customer", "liability_account": packs, "income_account": income, "adjustment_account": goodwill}),
        )
        .await);
    let gift = uid(&t
        .insert(&a, "StoredValueKind", json!({"kind_name": "Gift card", "company": cid, "liability_account": cards, "adjustment_account": goodwill}))
        .await);
    let manager = t.user("manager@packs.test", &["Bookings Manager"]).await;
    t.insert(
        &manager,
        "BookingSettings",
        json!({"company": cid, "public_page": true, "min_notice_minutes": 0, "max_advance_days": 60, "slot_interval_minutes": 60,
               "cancellation_window_hours": 24, "reschedule_window_hours": 0, "gift_card_kind": gift.to_string(), "bpay_payment_account": pay_account.to_string()}),
    )
    .await;
    let every: Vec<Value> = WEEK.iter().map(|d| json!({"weekday": d, "start_time": "09:00", "end_time": "18:00"})).collect();
    let mira = t
        .insert(&manager, "BookingStaff", json!({"display_name": "Mira", "email": "mira@packs.test", "time_zone": "Asia/Kolkata", "working_hours": every}))
        .await;
    let service = |name: &'static str, price: &'static str, item: Uuid, extra: Value| {
        let (t, manager, mira) = (&t, &manager, &mira);
        async move {
            let mut v = json!({"service_name": name, "duration_minutes": 60, "price": price, "item": item.to_string(), "staff": [{"staff": sid(mira)}]});
            v.as_object_mut().unwrap().extend(extra.as_object().cloned().unwrap_or_default());
            uid(&t.insert(manager, "BookingService", v).await)
        }
    };
    let class = service("Class", "20", class_item, json!({})).await;
    // Cancelled online up to a year ahead: three days ahead is inside its window.
    let strict = service("Strict class", "20", class_item, json!({"cancellation_window_hours": 8760})).await;
    let deep = service("Deep tissue", "50", deep_item, json!({})).await;
    let facial = service("Facial", "1000", deep_item, json!({"bpay_deposit_percent": "30"})).await;
    // The client: ERP's customer for their address, holding five classes, and the portal person signed in with it.
    let kim = uid(&t.insert(&a, "Customer", json!({"customer_name": "Kim", "customer_type": "Individual", "email": "kim@example.test"})).await);
    let issue = |kind: Uuid, amount: &'static str, holder: Option<Uuid>, code: Option<&'static str>, key: &'static str| {
        let (t, a) = (&t, &a);
        async move {
            let mut tx = t.k.db.tenant_tx(t.tenant).await.unwrap();
            let out = ferrum_app_erp::stored_value::issue(&t.k, a, &mut tx, kind, amount.parse().unwrap(), "sold at the desk", holder, code, None, key)
                .await
                .expect("issued");
            tx.commit().await.unwrap();
            out["account"].as_str().unwrap().parse::<Uuid>().unwrap()
        }
    };
    let kims = issue(pack, "5", Some(kim), None, "pack-kim").await;
    const CODE: &str = "GIFT-3000-0000-7777";
    let card = issue(gift, "30", None, Some(CODE), "card-30").await;
    let portal = {
        let id = t.k.create_user(&a, "kim@example.test", "Kim", None, &[], false).await.expect("user");
        t.k.set_user_kind(&a, id, "portal").await.expect("a portal person");
        let version = t.k.token_version(t.tenant, id).await.expect("token version");
        t.k.load_ctx(t.tenant, id, Some(version), "packs".into()).await.expect("ctx")
    };
    let balance = |acc: Uuid| {
        let t = &t;
        async move { dec_of(&t.get("StoredValueAccount", acc).await["balance"]) }
    };
    let bookings = "select count(*) from e_booking where tenant_id = $1 and $2::uuid is null";
    let credit_notes = "select count(*) from e_sales_invoice where tenant_id = $1 and is_return and return_against = $2 and docstatus = 1";
    let booked = |v: &Value| {
        let t = &t;
        let number = v["booking"]["number"].as_str().unwrap().to_string();
        async move { t.find_one("Booking", json!({"number": number})).await }
    };

    // ───────────── without_finance_packages_still_work: no Booking Memberships, none of its fields ─────────────
    let schema = t.k.registry.schema(t.tenant).await.unwrap();
    assert!(schema.entity("BookingService").unwrap().field("bmem_access").is_none(), "no bmem_ field without the connector");

    // ───────────── a_signed_in_client_books_with_their_package ─────────────
    let body = |svc: Uuid, hhmm: &str, pay_with: Value| json!({"service": svc.to_string(), "start_time": rfc(at(hhmm)), "name": "Kim", "email": "kim@example.test", "pay_with": pay_with});
    let (status, v) =
        site_as(&t, &portal, "POST", "/book", Some(body(class, "10:00", json!({"account": kims.to_string()})))).await.expect("booked with the package");
    assert_eq!(status, 201);
    assert_eq!((v["booking"]["paid_from"].clone(), dec_of(&v["booking"]["paid_units"])), (json!(true), "1".to_string()), "{v}");
    let first = booked(&v).await;
    let first_token = v["token"].as_str().unwrap().to_string();
    assert_eq!(first["customer"], json!(kim.to_string()), "the customer of the address they signed in with (customers_of)");
    assert_eq!((first["paid_from"].clone(), dec_of(&first["paid_units"])), (json!(kims.to_string()), "1".to_string()));
    let invoice = t.get("SalesInvoice", first["sales_invoice"].as_str().unwrap().parse().unwrap()).await;
    assert_eq!((invoice["docstatus"].clone(), dec_of(&invoice["outstanding_amount"])), (json!(1), "0".to_string()), "the invoice is paid");
    assert_eq!(balance(kims).await, "4");

    // ───────────── a_guest_cannot_use_a_package_without_signing_in ─────────────
    let before = t.scalar(bookings, None).await;
    let e = t.book(body(class, "11:00", json!({"account": kims.to_string()}))).await.unwrap_err();
    assert_eq!(e.status(), 403, "{e:?}");
    assert!(messages(&e).contains("sign in to pay with a package"), "{}", messages(&e));
    assert_eq!(t.scalar(bookings, None).await, before, "no booking is made");
    assert_eq!(balance(kims).await, "4");

    // ───────────── a_package_pays_once: asked again on the booking's page, under no key of the first ─────────────
    let again = site_as(&t, &portal, "POST", &format!("/manage/{first_token}/pay_from_package"), Some(json!({"account": kims.to_string()}))).await.unwrap_err();
    assert!(matches!(&again, Error::Conflict(m) if m.contains("already paid from a package")), "{again:?}");
    assert!(t.action(&manager, "Booking", uid(&first), "pay_from_package", json!({"account": kims.to_string()})).await.is_err(), "nor by staff");
    assert_eq!(balance(kims).await, "4", "not 3");

    // ───────────── cancelling_in_time_gives_the_unit_back_once ─────────────
    t.post_pub(&format!("/manage/{first_token}/cancel"), json!({"reason": "Cannot come"})).await.expect("cancelled in time");
    let b = t.get("Booking", uid(&first)).await;
    assert_eq!((b["status"].clone(), b["paid_back"].clone()), (json!("Cancelled"), json!(true)));
    assert_eq!(t.scalar(credit_notes, Some(invoice["id"].as_str().unwrap().parse().unwrap())).await, 1, "a credit note");
    assert_eq!(balance(kims).await, "5", "the class is back");
    ferrum_app_bookings::give_back(&t.k, t.tenant, uid(&first)).await.expect("a second run");
    assert_eq!(balance(kims).await, "5", "once");
    assert_eq!(t.scalar(credit_notes, Some(invoice["id"].as_str().unwrap().parse().unwrap())).await, 1, "one credit note");

    // ───────────── cancelling_late_keeps_the_unit; the business's cancellation gives it back ─────────────
    let (_, v) = site_as(&t, &portal, "POST", "/book", Some(body(strict, "12:00", json!({"account": kims.to_string()})))).await.expect("booked");
    let late = booked(&v).await;
    assert_eq!(balance(kims).await, "4");
    t.act(&manager, "Booking", uid(&late), "cancel_booking", json!({"reason": "Phoned: cannot come"})).await;
    let late_invoice: Uuid = late["sales_invoice"].as_str().unwrap().parse().unwrap();
    assert_ne!(t.get("Booking", uid(&late)).await["paid_back"], json!(true), "kept: cancelled inside its window");
    assert_eq!(balance(kims).await, "4", "the unit is spent");
    assert_eq!(t.scalar(credit_notes, Some(late_invoice)).await, 0, "no credit note");
    let (_, v) = site_as(&t, &portal, "POST", "/book", Some(body(strict, "13:00", json!({"account": kims.to_string()})))).await.expect("booked");
    let ours = booked(&v).await;
    assert_eq!(balance(kims).await, "3");
    t.act(&manager, "Booking", uid(&ours), "cancel_by_business", json!({"reason": "Mira is away"})).await;
    assert_eq!(t.get("Booking", uid(&ours)).await["paid_back"], json!(true));
    assert_eq!(balance(kims).await, "4", "the business let it go: back whatever the window");

    // ───────────── a_gift_card_pays_a_booking_in_part ─────────────
    let v = t.book(json!({"service": deep.to_string(), "start_time": rfc(at("14:00")), "name": "Lee", "email": "lee@example.test"})).await.expect("booked");
    let token = v["token"].as_str().unwrap().to_string();
    assert_eq!(v["booking"]["gift_cards"], json!(true), "the page offers gift cards");
    let paid = t.post_pub(&format!("/manage/{token}/pay_with_gift_card"), json!({"code": CODE})).await.expect("paid with the card");
    assert_eq!(
        (dec_of(&paid["paid"]["amount"]), dec_of(&paid["paid"]["balance"]), dec_of(&paid["paid"]["still_owed"])),
        ("30".to_string(), "0".to_string(), "20".to_string()),
        "{paid}"
    );
    assert_eq!(balance(card).await, "0");
    let code_seen = |table: &'static str| {
        let t = &t;
        async move { t.scalar(&format!("select count(*) from {table} x where $1::uuid is not null and $2::uuid is null and x::text like '%{CODE}%'"), None).await }
    };
    assert_eq!(code_seen("audit_event").await, 0, "the code is in no audit entry");
    assert_eq!(code_seen("logic_effect").await, 0, "nor in a receipt");

    // ───────────── a_deposit_service_refuses_pay_with_at_booking ─────────────
    let before = t.scalar(bookings, None).await;
    let e = t
        .book(json!({"service": facial.to_string(), "start_time": rfc(at("15:00")), "name": "Lee", "email": "lee@example.test", "pay_with": {"gift_card": {"code": CODE}}}))
        .await
        .unwrap_err();
    assert_eq!(e.status(), 422, "{e:?}");
    assert!(messages(&e).contains("this service takes a deposit: pay it on the booking's page"), "{}", messages(&e));
    assert_eq!(t.scalar(bookings, None).await, before, "no booking is made");
}

#[test]
fn memberships_end_to_end() {
    run(memberships());
}

/// S3-9, Booking Memberships: a members-only service refuses a customer whose subscriptions give no access, and a
/// member pays the member price; where Finance cannot answer, a members-only service is closed and others book at their
/// price.
async fn memberships() {
    // members_only_services_refuse_non_members, members_get_the_member_rate
    members_with(false).await;
    // finance_unavailable_refuses_members_only
    members_with(true).await;
}

async fn members_with(refused: bool) {
    let extra: &[&str] = if refused { &["finance", "bookings_memberships", "finance_refused"] } else { &["finance", "bookings_memberships"] };
    let t = boot(if refused { "members-off" } else { "members" }, extra).await;
    let ist: Tz = "Asia/Kolkata".parse().unwrap();
    let day = Utc::now().with_timezone(&ist).date_naive() + Duration::days(3);
    let at = |hhmm: &str| rfc(local(ist, day, hhmm));
    let a = at_screen(&t.k, &t.admin).await;
    let inr = t.find_one("Currency", json!({"code": "INR"})).await;
    let cid = uid(&t.insert(&a, "Company", json!({"company_name": "Yoga Club", "abbr": "YC", "default_currency": inr["id"]})).await).to_string();
    let services_group = t.find_one("ItemGroup", json!({"group_name": "Services"})).await;
    let nos = t.find_one("Uom", json!({"uom_name": "Nos"})).await;
    let item = uid(&t
        .insert(
            &a,
            "Item",
            json!({"item_code": "YOGA", "item_name": "Yoga", "item_group": services_group["id"], "stock_uom": nos["id"], "is_stock_item": false}),
        )
        .await)
    .to_string();
    // What the plan gives, the plan, and one customer who holds it.
    let access = uid(&t.insert(&a, "SubscriptionAccess", json!({"access_name": "Studio members"})).await).to_string();
    let plan = uid(&t
        .insert(
            &a,
            "SubscriptionPlan",
            json!({"plan_name": "Monthly membership", "item": item, "currency": inr["id"], "price": "100", "billing_interval": "Month", "access": [{"access": access}]}),
        )
        .await)
    .to_string();
    let customer = |name: &'static str| {
        let (t, a) = (&t, &a);
        async move { uid(&t.insert(a, "Customer", json!({"customer_name": name, "customer_type": "Individual"})).await).to_string() }
    };
    let (member, other) = (customer("Mem").await, customer("Otto").await);
    let today = Utc::now().with_timezone(&ist).date_naive().to_string();
    t.insert(&a, "Subscription", json!({"company": cid, "customer": member, "plans": [{"plan": plan, "qty": 1}], "start_date": today})).await;
    let manager = t.user("manager@members.test", &["Bookings Manager"]).await;
    t.insert(
        &manager,
        "BookingSettings",
        json!({"company": cid, "public_page": true, "min_notice_minutes": 0, "max_advance_days": 60, "slot_interval_minutes": 60, "bmem_join_url": "https://shop.example/plan"}),
    )
    .await;
    let every: Vec<Value> = WEEK.iter().map(|d| json!({"weekday": d, "start_time": "09:00", "end_time": "18:00"})).collect();
    let tara = t
        .insert(&manager, "BookingStaff", json!({"display_name": "Tara", "email": "tara@members.test", "time_zone": "Asia/Kolkata", "working_hours": every}))
        .await;
    let members_only = uid(&t
        .insert(
            &manager,
            "BookingService",
            json!({"service_name": "Members yoga", "duration_minutes": 60, "price": "20", "item": item, "staff": [{"staff": sid(&tara)}],
                   "bmem_access": access, "bmem_members_only": true}),
        )
        .await)
    .to_string();
    let open = uid(&t
        .insert(
            &manager,
            "BookingService",
            json!({"service_name": "Open yoga", "duration_minutes": 60, "price": "20", "capacity": 4, "item": item, "staff": [{"staff": sid(&tara)}],
                   "bmem_access": access, "bmem_member_rate": "12"}),
        )
        .await)
    .to_string();
    let book = |service: &str, hhmm: &str, customer: &str, seats: i64| {
        let (t, manager) = (&t, &manager);
        let v = json!({"service": service, "start_time": at(hhmm), "customer": customer, "seats": seats});
        async move { t.k.insert(manager, "Booking", obj(v)).await }
    };

    if !refused {
        // ───────────── members_only_services_refuse_non_members ─────────────
        let e = book(&members_only, "10:00", &other, 1).await.unwrap_err();
        assert!(messages(&e).contains("this service is for members"), "{}", messages(&e));
        assert!(messages(&e).contains("Join at https://shop.example/plan"), "{}", messages(&e));
        let ok = book(&members_only, "10:00", &member, 1).await.expect("a member books");
        assert_eq!(ok["status"], json!("Confirmed"));

        // ───────────── members_get_the_member_rate ─────────────
        let m = book(&open, "12:00", &member, 2).await.expect("a member books");
        assert_eq!((dec_of(&m["rate"]), dec_of(&m["amount"])), ("12".to_string(), "24".to_string()), "the member price, times the seats");
        let n = book(&open, "12:00", &other, 2).await.expect("a non-member books");
        assert_eq!((dec_of(&n["rate"]), dec_of(&n["amount"])), ("20".to_string(), "40".to_string()), "the price");
    } else {
        // ───────────── finance_unavailable_refuses_members_only ─────────────
        let e = book(&members_only, "10:00", &member, 1).await.unwrap_err();
        assert!(messages(&e).contains("membership cannot be checked right now: this service cannot be booked online"), "{}", messages(&e));
        let n = book(&open, "12:00", &member, 2).await.expect("not members-only: booked");
        assert_eq!((dec_of(&n["rate"]), dec_of(&n["amount"])), ("20".to_string(), "40".to_string()), "at its price");
    }
}

// ───────────── bookings-interapp-comms: meetings and guest mail through Comms' operations ─────────────

/// A clinic with the real Mail, Chat and Calendar app and the meeting server stand-in (`meet` true), with `extra`
/// packages, Noor working every day and a Video Consult with no link of its own: the kit, its admin and the service.
async fn meet_world(slug: &str, extra: &[&str], meet: bool) -> (T, Ctx, Uuid) {
    // SAFETY: the tests of this file run one at a time (`run`).
    unsafe {
        for (var, value) in [("FERRUM_MEET_URL", "wss://meet.clinic.test"), ("FERRUM_MEET_API_URL", "http://127.0.0.1:1")] {
            if meet { std::env::set_var(var, value) } else { std::env::remove_var(var) }
        }
    }
    let mut all = vec!["comms_app"];
    all.extend_from_slice(extra);
    let t = boot(slug, &all).await;
    let comms = COMMS_VAULT.lock().unwrap_or_else(|e| e.into_inner()).clone().expect("Comms' handle");
    for (name, value) in [("meet.key", "APIclinic"), ("meet.secret", "clinic-secret")] {
        use ferrum_kernel::vault::{New, Rule, Scope, Zeroizing};
        let rule = Rule { reveal: name == "meet.key", hosts: vec!["meet.clinic.test".into(), "127.0.0.1".into()], ..Default::default() };
        comms.set(&t.k, Scope::Installation, name, New::Value(Zeroizing::new(value.as_bytes().to_vec())), rule).await.expect("set");
    }
    let a = t.admin.clone();
    let comms_settings = uid(&t.find_one("CommsSettings", json!({})).await);
    t.update(&a, "CommsSettings", comms_settings, json!({"public_url": format!("https://{slug}.test")})).await;
    t.insert(&a, "BookingSettings", json!({"public_page": true, "min_notice_minutes": 0, "max_advance_days": 60, "slot_interval_minutes": 60, "public_url": format!("https://{slug}.test")}))
        .await;
    t.user(&format!("noor@{slug}.test"), &["Bookings User"]).await;
    let hours: Vec<Value> = WEEK.iter().map(|d| json!({"weekday": d, "start_time": "09:00", "end_time": "18:00"})).collect();
    let noor = t
        .insert(&a, "BookingStaff", json!({"display_name": "Noor", "email": format!("noor@{slug}.test"), "time_zone": "Asia/Kolkata", "working_hours": hours}))
        .await;
    let svc = uid(&t
        .insert(
            &a,
            "BookingService",
            json!({"service_name": "Video Consult", "duration_minutes": 60, "price": "0", "location_type": "Video", "staff": [{"staff": sid(&noor)}]}),
        )
        .await);
    (t, a, svc)
}

/// A public booking of `svc` three days ahead at `hhmm`: the stored booking.
async fn meet_book(t: &T, svc: Uuid, hhmm: &str, who: &str) -> Doc {
    let ist: Tz = "Asia/Kolkata".parse().unwrap();
    let day = Utc::now().with_timezone(&ist).date_naive() + Duration::days(3);
    let v = t
        .book(
            json!({"service": svc.to_string(), "start_time": rfc(local(ist, day, hhmm)), "name": who, "email": format!("{}@example.test", who.to_lowercase())}),
        )
        .await
        .expect("booked");
    t.find_one("Booking", json!({"number": v["booking"]["number"]})).await
}

/// The meetings of a booking, open ones first.
async fn meetings_of(t: &T, b: Uuid) -> Vec<Doc> {
    let mut found = t.list(&t.admin, "RecordMeeting", json!([["reference_entity", "=", "Booking"], ["reference_id", "=", b.to_string()]])).await.unwrap();
    found.sort_by_key(|m| !m.get("ended_at").is_none_or(Value::is_null));
    found
}

#[test]
fn a_video_booking_opens_its_meeting_in_its_own_transaction() {
    run(async {
        let (t, a, svc) = meet_world("vidone", &["bookings_comms"], true).await;
        let b = meet_book(&t, svc, "10:00", "Ana").await;
        let ms = meetings_of(&t, uid(&b)).await;
        assert_eq!(ms.len(), 1, "one meeting");
        let noor = t.texts("select id::text from app_user where tenant_id = $1 and email = 'noor@vidone.test' and $2::uuid is null", None).await;
        assert_eq!((ms[0]["host"].clone(), b["bcm_meeting"].clone()), (json!(noor[0]), ms[0]["id"].clone()), "hosted by the staff member");
        assert!(b["location"].as_str().is_some_and(|l| l.contains("/meet/guest/")), "{}", b["location"]);
        // Fault 1: a booking refused at save leaves no meeting behind (the second booking of the same time).
        let ist: Tz = "Asia/Kolkata".parse().unwrap();
        let day = Utc::now().with_timezone(&ist).date_naive() + Duration::days(3);
        let before = t.scalar("select count(*) from e_record_meeting where tenant_id = $1 and $2::uuid is null", None).await;
        let clash =
            t.k.insert(
                &a,
                "Booking",
                obj(json!({"service": svc.to_string(), "start_time": rfc(local(ist, day, "10:00")), "guest_name": "Bo", "guest_email": "bo@example.test"})),
            )
            .await;
        assert!(clash.is_err(), "the time is taken");
        assert_eq!(
            t.scalar("select count(*) from e_record_meeting where tenant_id = $1 and $2::uuid is null", None).await,
            before,
            "nothing of the refused booking"
        );
    });
}

#[test]
fn a_booking_waiting_for_its_deposit_has_no_meeting_until_confirmed() {
    run(async {
        let (t, _a, svc) = meet_world("vidwait", &["bookings_comms"], true).await;
        // Waiting for the business's confirmation stands for waiting for a deposit: the base hook sees the final status.
        let settings = uid(&t.find_one("BookingSettings", json!({})).await);
        t.update(&t.admin, "BookingSettings", settings, json!({"approval_required": true})).await;
        let b = meet_book(&t, svc, "11:00", "Bea").await;
        assert_eq!((b["status"].clone(), b["location"].clone()), (json!("Pending"), Value::Null));
        assert!(meetings_of(&t, uid(&b)).await.is_empty(), "no meeting while it waits");
        t.act(&t.admin, "Booking", uid(&b), "confirm", json!({})).await;
        assert_eq!(meetings_of(&t, uid(&b)).await.len(), 1);
        assert!(t.get("Booking", uid(&b)).await["location"].as_str().is_some_and(|l| l.contains("/meet/guest/")));
    });
}

#[test]
fn a_moved_booking_moves_its_meeting_and_keeps_its_link() {
    run(async {
        let (t, a, svc) = meet_world("vidmove", &["bookings_comms"], true).await;
        let b = meet_book(&t, svc, "10:00", "Cy").await;
        let ist: Tz = "Asia/Kolkata".parse().unwrap();
        let day = Utc::now().with_timezone(&ist).date_naive() + Duration::days(3);
        let moved = t.act(&a, "Booking", uid(&b), "reschedule", json!({"start_time": rfc(local(ist, day, "11:00"))})).await;
        let ms = meetings_of(&t, uid(&b)).await;
        assert_eq!((ms.len(), ms[0]["id"].clone()), (1, b["bcm_meeting"].clone()), "the same meeting");
        assert_eq!((instant(&ms[0]["starts_at"]), instant(&ms[0]["ends_at"])), (local(ist, day, "11:00"), local(ist, day, "12:00")));
        assert_eq!(moved["location"], b["location"], "the guest's link stays");
    });
}

#[test]
fn a_cancelled_booking_ends_its_meeting_once() {
    run(async {
        let (t, a, svc) = meet_world("vidend", &["bookings_comms"], true).await;
        let b = meet_book(&t, svc, "10:00", "Di").await;
        let jobs = "select count(*) from job where tenant_id = $1 and kind like 'comms.%' and status = 'queued' and $2::uuid is null";
        let before = t.scalar(jobs, None).await;
        t.act(&a, "Booking", uid(&b), "cancel_booking", json!({})).await;
        let ms = meetings_of(&t, uid(&b)).await;
        assert!(ms.len() == 1 && !ms[0]["ended_at"].is_null(), "ended in the booking's transaction");
        assert_eq!(t.scalar(jobs, None).await, before + 1, "Comms closes the room after the commit, by its own job");
        assert!(t.action(&a, "Booking", uid(&b), "cancel_booking", json!({})).await.is_err(), "already cancelled");
        assert_eq!(t.scalar(jobs, None).await, before + 1, "nothing queued again");
    });
}

#[test]
fn a_restored_booking_gets_a_new_meeting() {
    run(async {
        let (t, a, svc) = meet_world("vidback", &["bookings_comms"], true).await;
        let settings = uid(&t.find_one("BookingSettings", json!({})).await);
        t.update(&a, "BookingSettings", settings, json!({"approval_required": true})).await;
        let b = meet_book(&t, svc, "10:00", "Eli").await;
        t.act(&a, "Booking", uid(&b), "confirm", json!({})).await;
        let first = t.get("Booking", uid(&b)).await;
        // Expired, then back at its time (as a deposit paid late restores it).
        let ctx = Ctx::system(t.tenant, t.k.registry.schema(t.tenant).await.unwrap());
        let mut tx = t.k.db.tenant_tx(t.tenant).await.unwrap();
        t.k.update_tx(&ctx, &mut tx, "Booking", uid(&b), obj(json!({"status": "Expired"})), None).await.unwrap();
        t.k.update_tx(&ctx, &mut tx, "Booking", uid(&b), obj(json!({"status": "Confirmed"})), None).await.unwrap();
        tx.commit().await.unwrap();
        let ms = meetings_of(&t, uid(&b)).await;
        assert_eq!(ms.len(), 2, "a second meeting, the first ended: {ms:?}");
        assert!(ms[0]["ended_at"].is_null() && !ms[1]["ended_at"].is_null());
        let again = t.get("Booking", uid(&b)).await;
        assert_ne!(again["location"], first["location"], "a new link");
    });
}

#[test]
fn a_meeting_that_cannot_be_made_never_stops_a_booking() {
    run(async {
        let (t, _a, svc) = meet_world("vidnone", &["bookings_comms"], false).await;
        let b = meet_book(&t, svc, "10:00", "Fay").await;
        assert_eq!((b["status"].clone(), b["location"].clone()), (json!("Confirmed"), Value::Null));
        assert!(meetings_of(&t, uid(&b)).await.is_empty());
    });
}

#[test]
fn without_the_comms_connector_a_video_booking_has_no_link() {
    run(async {
        let (t, _a, svc) = meet_world("vidbare", &[], true).await;
        let b = meet_book(&t, svc, "10:00", "Gil").await;
        assert_eq!(b["location"], Value::Null);
        assert!(meetings_of(&t, uid(&b)).await.is_empty());
        t.maintain(Utc::now()).await;
        assert!(t.mails_to("gil@example.test").await.is_empty(), "no Communication without the connector");
        let rows = t.texts("select template from message_send where tenant_id = $1 and recipient = 'gil@example.test' and $2::uuid is null", None).await;
        assert!(!rows.is_empty(), "the guest's mail goes through the platform's messages");
    });
}

#[test]
fn guest_mail_goes_through_comms_create_once() {
    run(async {
        let (t, _a, svc) = meet_world("vidmail", &["bookings_comms"], true).await;
        meet_book(&t, svc, "10:00", "Hal").await;
        t.maintain(Utc::now()).await;
        t.maintain(Utc::now()).await;
        let mails = t.mails_to("hal@example.test").await;
        assert_eq!(mails.len(), 1, "one mail for the confirmation, however often upkeep runs: {mails:?}");
        assert!(mails[0]["ics"].as_str().is_some_and(|i| i.contains("BEGIN:VCALENDAR")), "with its invitation");
        let receipts: Vec<_> = receipts_of(&t).await.into_iter().filter(|r| r.1 == "comms.communication.create").collect();
        assert_eq!(receipts.len(), 1, "asked once, under the notice's key");
        assert!(receipts[0].2.contains("booking-mail:"), "{receipts:?}");
    });
}

// ───────────── S2-B2: staff calendars through Comms ─────────────

/// Noor's own calendar in Comms (made when she has none yet): its id.
async fn noor_calendar(t: &T, slug: &str) -> Uuid {
    let owner = format!("noor@{slug}.test");
    if let Some(c) = t.list(&t.admin, "Calendar", json!([["owner", "=", owner.clone()]])).await.unwrap().first() {
        return uid(c);
    }
    uid(&t.insert(&t.admin, "Calendar", json!({"calendar_name": "Noor", "owner": owner})).await)
}

/// Something of Noor's own in Comms that makes her busy, three days ahead from `from` to `to`.
async fn noor_busy(t: &T, slug: &str, from: &str, to: &str) -> Uuid {
    let ist: Tz = "Asia/Kolkata".parse().unwrap();
    let day = Utc::now().with_timezone(&ist).date_naive() + Duration::days(3);
    let cal = noor_calendar(t, slug).await;
    uid(&t
        .insert(
            &t.admin,
            "CalendarEvent",
            json!({"subject": "Dentist", "calendar": cal.to_string(), "owner": format!("noor@{slug}.test"),
            "starts_at": rfc(local(ist, day, from)), "ends_at": rfc(local(ist, day, to))}),
        )
        .await)
}

/// Noor's offered times three days ahead for `svc`.
async fn noor_times(t: &T, svc: Uuid) -> Vec<String> {
    let ist: Tz = "Asia/Kolkata".parse().unwrap();
    let day = Utc::now().with_timezone(&ist).date_naive() + Duration::days(3);
    let noor = t.find_one("BookingStaff", json!({"display_name": "Noor"})).await;
    times_for(&t.get_pub(&format!("/slots?service={svc}&from={day}&to={day}&time_zone=Asia/Kolkata")).await, &sid(&noor))
}

/// The booking's event in Noor's calendar.
async fn event_of(t: &T, b: Uuid) -> Vec<Doc> {
    t.list(&t.admin, "CalendarEvent", json!([["reference_entity", "=", "Booking"], ["reference_id", "=", b.to_string()]])).await.unwrap()
}

#[test]
fn a_confirmed_booking_is_in_the_staff_calendar_once() {
    run(async {
        let (t, a, svc) = meet_world("calonce", &["bookings_comms"], true).await;
        noor_calendar(&t, "calonce").await;
        let b = meet_book(&t, svc, "10:00", "Ana").await;
        let ev = event_of(&t, uid(&b)).await;
        assert_eq!(ev.len(), 1);
        assert_eq!((ev[0]["owner"].clone(), ev[0]["locked"].clone()), (json!("noor@calonce.test"), json!(true)));
        assert!(ev[0].get("free").is_none_or(|f| f == &json!(false)), "busy for colleagues");
        assert_eq!((instant(&ev[0]["starts_at"]), instant(&ev[0]["ends_at"])), (instant(&b["start_time"]), instant(&b["end_time"])));
        t.update(&a, "Booking", uid(&b), json!({"notes": "Bring the X-ray"})).await;
        assert_eq!(event_of(&t, uid(&b)).await.len(), 1, "no second event");
        let updates = receipts_of(&t).await.into_iter().filter(|r| r.1 == "comms.calendar_event.update").count();
        assert_eq!(updates, 0, "nothing changed that the event shows");
    });
}

#[test]
fn a_rescheduled_booking_moves_its_event() {
    run(async {
        let (t, a, svc) = meet_world("calmove", &["bookings_comms"], true).await;
        noor_calendar(&t, "calmove").await;
        let b = meet_book(&t, svc, "10:00", "Bo").await;
        let ist: Tz = "Asia/Kolkata".parse().unwrap();
        let day = Utc::now().with_timezone(&ist).date_naive() + Duration::days(3);
        t.act(&a, "Booking", uid(&b), "reschedule", json!({"start_time": rfc(local(ist, day, "12:00"))})).await;
        let ev = event_of(&t, uid(&b)).await;
        assert_eq!((ev.len(), t.get("Booking", uid(&b)).await["bcm_event"].clone()), (1, ev[0]["id"].clone()), "the same event");
        assert_eq!(instant(&ev[0]["starts_at"]), local(ist, day, "12:00"));
    });
}

#[test]
fn a_cancelled_booking_cancels_its_event() {
    run(async {
        let (t, a, svc) = meet_world("calcancel", &["bookings_comms"], true).await;
        noor_calendar(&t, "calcancel").await;
        let b = meet_book(&t, svc, "10:00", "Cy").await;
        t.act(&a, "Booking", uid(&b), "cancel_booking", json!({})).await;
        let ev = event_of(&t, uid(&b)).await;
        assert_eq!((ev.len(), ev[0]["status"].clone()), (1, json!("Cancelled")), "updated, not deleted");
        // Restored: the same event, Confirmed again.
        let ctx = Ctx::system(t.tenant, t.k.registry.schema(t.tenant).await.unwrap());
        let mut tx = t.k.db.tenant_tx(t.tenant).await.unwrap();
        t.k.update_tx(&ctx, &mut tx, "Booking", uid(&b), obj(json!({"status": "Confirmed"})), None).await.unwrap();
        tx.commit().await.unwrap();
        let ev = event_of(&t, uid(&b)).await;
        assert_eq!((ev.len(), ev[0]["status"].clone()), (1, json!("Confirmed")));
    });
}

#[test]
fn busy_from_comms_hides_slots() {
    run(async {
        let (t, _a, svc) = meet_world("calbusy", &["bookings_comms"], true).await;
        let noor = uid(&t.find_one("BookingStaff", json!({"display_name": "Noor"})).await);
        assert!(noor_times(&t, svc).await.contains(&"10:00".to_string()), "free before");
        noor_busy(&t, "calbusy", "10:00", "11:00").await;
        t.maintain(Utc::now()).await;
        assert!(!noor_times(&t, svc).await.contains(&"10:00".to_string()), "busy in Comms: not offered");
        assert_eq!(t.scalar("select count(*) from bookings_outside_busy where tenant_id = $1 and staff = $2", Some(noor)).await, 1);
        let read = t.get("BookingStaff", noor).await;
        assert!(read["outside_calendar_read"].is_string() && read["outside_calendar_error"].is_null(), "{read:?}");
    });
}

#[test]
fn busy_changed_marks_a_clash() {
    run(async {
        let (t, a, svc) = meet_world("calclash", &["bookings_comms"], true).await;
        noor_calendar(&t, "calclash").await;
        let b = meet_book(&t, svc, "14:00", "Di").await;
        t.maintain(Utc::now()).await;
        assert_eq!(t.get("Booking", uid(&b)).await["outside_clash"], json!(false));
        noor_busy(&t, "calclash", "14:00", "15:00").await;
        // Comms says her busy times changed: read at once, not at the next quarter hour.
        while t.k.dispatch_outbox_once().await.unwrap() > 0 {}
        assert_eq!(t.get("Booking", uid(&b)).await["outside_clash"], json!(true), "marked");
        let told = "select count(*) from notification where tenant_id = $1 and title like 'Clashes with your calendar%' and $2::uuid is null";
        assert_eq!(t.scalar(told, None).await, 1, "Noor is told once");
        while t.k.dispatch_outbox_once().await.unwrap() > 0 {}
        assert_eq!(t.scalar(told, None).await, 1, "an event heard twice is read once");
        t.act(&a, "Booking", uid(&b), "keep_despite_clash", json!({})).await;
        let kept = t.get("Booking", uid(&b)).await;
        assert!(kept["outside_clash"] == json!(false) && kept["outside_clash_kept"].is_string(), "{kept:?}");
        t.maintain(Utc::now() + Duration::minutes(20)).await;
        assert_eq!(t.get("Booking", uid(&b)).await["outside_clash"], json!(false), "kept stays kept");
    });
}

#[test]
fn the_bookings_own_event_never_marks_a_clash() {
    run(async {
        let (t, _a, svc) = meet_world("calown", &["bookings_comms"], true).await;
        noor_calendar(&t, "calown").await;
        let b = meet_book(&t, svc, "10:00", "Eve").await;
        assert_eq!(event_of(&t, uid(&b)).await.len(), 1, "the booking is in her calendar");
        t.maintain(Utc::now()).await;
        assert_eq!(t.get("Booking", uid(&b)).await["outside_clash"], json!(false), "its own event is not a clash");
    });
}

#[test]
fn a_staff_member_without_a_calendar_has_no_outside_busy() {
    run(async {
        let (t, _a, _svc) = meet_world("calnone", &["bookings_comms"], true).await;
        let noor = uid(&t.find_one("BookingStaff", json!({"display_name": "Noor"})).await);
        t.maintain(Utc::now()).await;
        assert_eq!(t.scalar("select count(*) from bookings_outside_busy where tenant_id = $1 and staff = $2", Some(noor)).await, 0);
        assert!(t.get("BookingStaff", noor).await["outside_calendar_error"].is_null());
    });
}

#[test]
fn without_comms_booking_works_without_outside_busy() {
    run(async {
        let (t, _a, svc) = meet_world("calbare", &[], true).await;
        let b = meet_book(&t, svc, "10:00", "Fay").await;
        t.maintain(Utc::now()).await;
        assert_eq!(b["status"], json!("Confirmed"));
        assert_eq!(t.scalar("select count(*) from bookings_outside_busy where tenant_id = $1 and $2::uuid is null", None).await, 0);
        assert!(event_of(&t, uid(&b)).await.is_empty(), "no event written");
    });
}

#[test]
fn every_guest_notice_goes_by_text_when_the_guest_gave_a_number() {
    run(every_guest_notice_by_text());
}

/// S2-B1-rest: a guest who gave a number gets each notice by text too (confirmed, moved, cancelled), once each under
/// the notice's claim; a guest who gave none gets the e-mail alone.
async fn every_guest_notice_by_text() {
    ferrum_kernel::env::set(HashMap::from([("FERRUM_TELECOM_SIMULATOR_OPEN".to_string(), Some("true".to_string()))]));
    let t = boot("notices", &["telecom", "comms", "bookings_comms"]).await;
    let a = t.admin.clone();
    ferrum_app_telecom::maintenance(&t.k, t.tenant).await.expect("Telecom's upkeep");
    run_jobs(&t.k).await;
    let text_on = || async { t.k.message_channels(&a).await.unwrap().iter().any(|c| c["kind"] == "text" && c["enabled"] == true) };
    if !text_on().await {
        let account = t.k.list(&a, "TelecomAccount", &Default::default()).await.expect("accounts").rows.first().cloned().expect("Telecom's account");
        let screen = at_screen(&t.k, &a).await;
        t.k.run_action(&screen, "TelecomAccount", uid(&account), "connect_channels", json!({"kinds": "text"})).await.expect("connected");
        run_jobs(&t.k).await;
    }
    let ist: Tz = "Asia/Kolkata".parse().unwrap();
    let day = Utc::now().with_timezone(&ist).date_naive() + Duration::days(3);
    t.insert(&a, "BookingSettings", json!({"public_page": true, "min_notice_minutes": 0, "max_advance_days": 60, "slot_interval_minutes": 60})).await;
    let every: Vec<Value> = WEEK.iter().map(|d| json!({"weekday": d, "start_time": "09:00", "end_time": "18:00"})).collect();
    let staff =
        t.insert(&a, "BookingStaff", json!({"display_name": "Noor", "email": "noor@notices.test", "time_zone": "Asia/Kolkata", "working_hours": every})).await;
    let svc = uid(&t.insert(&a, "BookingService", json!({"service_name": "Visit", "duration_minutes": 60, "staff": [{"staff": sid(&staff)}]})).await);
    let book = |hhmm: &'static str, extra: Value| {
        let t = &t;
        async move {
            let mut body = json!({"service": svc.to_string(), "start_time": rfc(local(ist, day, hhmm)), "name": "Ravi Kumar", "email": "ravi@example.test"});
            for (k, v) in extra.as_object().cloned().unwrap_or_default() {
                body[k] = v;
            }
            let v = t.book(body).await.expect("booked");
            uid(&t.find_one("Booking", json!({"number": v["booking"]["number"]})).await)
        }
    };
    let texts = "select template || '/' || state from message_send where tenant_id = $1 and channel = 'text' and record_id = $2 order by created_at";
    let with_number = book("10:00", json!({"phone": "+91 98200 12345"})).await;
    let without = book("12:00", json!({"email": "mira@example.test"})).await;
    for _ in 0..2 {
        t.maintain(Utc::now()).await;
    }
    t.act(&a, "Booking", with_number, "reschedule", json!({"start_time": rfc(local(ist, day, "11:00"))})).await;
    for _ in 0..2 {
        t.maintain(Utc::now()).await;
    }
    t.act(&a, "Booking", with_number, "cancel_booking", json!({})).await;
    for _ in 0..2 {
        t.maintain(Utc::now()).await;
    }
    assert_eq!(
        t.texts(texts, Some(with_number)).await,
        ["bookings.guest_confirmed/queued", "bookings.guest_rescheduled/queued", "bookings.guest_cancelled/queued"],
        "one text for each notice, however often upkeep runs"
    );
    assert!(t.texts(texts, Some(without)).await.is_empty(), "no number, no text");
    let claims = "select channel from bookings_notice where tenant_id = $1 and booking_id = $2 and kind = 'change' order by key";
    assert!(t.texts(claims, Some(with_number)).await.iter().all(|c| c.starts_with("email+text")), "{:?}", t.texts(claims, Some(with_number)).await);
}

// ───────────── S11-C9: feedback after a completed booking ─────────────

/// A spa with Forms and `extra`, a published NPS survey named by Booking Settings, and a booking of yesterday's
/// slot to complete (booked by staff, already started): the kit, the admin, the survey, the service and the booking.
async fn feedback_world(slug: &str, extra: &[&str], email: Option<&str>) -> (T, Ctx, Uuid, Uuid, Uuid) {
    let mut all = vec!["forms"];
    all.extend_from_slice(extra);
    let t = boot(slug, &all).await;
    let a = t.admin.clone();
    let form = t
        .insert(
            &a,
            "Form",
            json!({"title": "How was your visit?", "kind": "Survey", "access": "Public", "survey_metric": "NPS", "metric_question": "nps",
        "questions": [{"key": "nps", "label": "How likely are you to recommend us?", "question_type": "nps"}]}),
        )
        .await;
    t.act(&a, "Form", uid(&form), "publish", json!({})).await;
    let with_form = extra.contains(&"bookings_forms");
    let mut settings = json!({"public_page": true, "min_notice_minutes": 0, "max_advance_days": 60, "slot_interval_minutes": 60});
    if with_form {
        settings["bfo_feedback_form"] = json!(sid(&form));
    }
    t.insert(&a, "BookingSettings", settings).await;
    let every: Vec<Value> = WEEK.iter().map(|d| json!({"weekday": d, "start_time": "00:00", "end_time": "23:59"})).collect();
    let staff =
        t.insert(&a, "BookingStaff", json!({"display_name": "Noor", "email": format!("noor@{slug}.test"), "time_zone": "UTC", "working_hours": every})).await;
    let svc = uid(&t.insert(&a, "BookingService", json!({"service_name": "Facial", "duration_minutes": 60, "staff": [{"staff": sid(&staff)}]})).await);
    // Started an hour ago (whole hours, on the grid): it can be completed.
    let start = Utc::now().with_timezone(&chrono_tz::UTC).date_naive().and_hms_opt(0, 0, 0).unwrap().and_utc()
        + Duration::hours((Utc::now().timestamp() / 3600 % 24) - 1);
    let mut body = json!({"service": svc.to_string(), "start_time": rfc(start), "guest_name": "Ann Lee"});
    if let Some(e) = email {
        body["guest_email"] = json!(e);
    }
    let b = uid(&t.insert(&a, "Booking", body).await);
    (t, a, uid(&form), svc, b)
}

/// The survey invitations about a booking.
async fn invitations(t: &T, b: Uuid) -> Vec<Doc> {
    t.list(&t.admin, "FormInvitation", json!([["subject_entity", "=", "Booking"], ["subject_id", "=", b.to_string()]])).await.unwrap()
}

#[test]
fn a_completed_booking_gets_one_feedback_survey() {
    run(async {
        let (t, a, _form, _svc, b) = feedback_world("fbonce", &["bookings_forms"], Some("ann@example.test")).await;
        t.act(&a, "Booking", b, "complete", json!({})).await;
        let inv = invitations(&t, b).await;
        assert_eq!(inv.len(), 1, "{inv:?}");
        assert_eq!(inv[0]["event_key"], json!(format!("feedback:{b}")));
        t.update(&a, "Booking", b, json!({"notes": "All good"})).await;
        assert_eq!(invitations(&t, b).await.len(), 1, "a second save of a completed booking asks nothing");
    });
}

#[test]
fn the_score_comes_back_by_event() {
    run(async {
        let (t, a, form, _svc, b) = feedback_world("fbscore", &["bookings_forms"], Some("ann@example.test")).await;
        t.act(&a, "Booking", b, "complete", json!({})).await;
        // Forms' word that the guest answered 9 (its own path from the public page to this event is Forms' tested one).
        let answered = |revision: i64, score: &str| {
            let (t, score) = (&t, score.to_string());
            async move {
                let mut tx = t.k.db.tenant_tx(t.tenant).await.unwrap();
                let payload = json!({"form": form, "invitation": null, "response": Uuid::now_v7(), "revision": revision, "subject_entity": "Booking",
                    "subject_id": b.to_string(), "event_key": format!("feedback:{b}"), "metric": "NPS", "metric_score": score});
                ferrum_kernel::outbox::enqueue(&mut tx, t.tenant, "forms.survey_answered", Some("FormResponse"), None, payload).await.unwrap();
                tx.commit().await.unwrap();
                while t.k.dispatch_outbox_once().await.unwrap() > 0 {}
            }
        };
        answered(1, "9").await;
        let got = t.get("Booking", b).await;
        assert_eq!((dec_of(&got["bfo_score"]), got["bfo_metric"].clone(), got["bfo_revision"].clone()), ("9".to_string(), json!("NPS"), json!(1)));
        answered(2, "7").await;
        assert_eq!(dec_of(&t.get("Booking", b).await["bfo_score"]), "7", "a newer answer");
        answered(1, "10").await;
        assert_eq!(dec_of(&t.get("Booking", b).await["bfo_score"]), "7", "an older revision changes nothing");
    });
}

#[test]
fn a_no_show_is_not_asked() {
    run(async {
        let (t, a, _form, _svc, b) = feedback_world("fbnoshow", &["bookings_forms"], Some("ann@example.test")).await;
        t.act(&a, "Booking", b, "mark_no_show", json!({})).await;
        assert!(invitations(&t, b).await.is_empty());
    });
}

#[test]
fn a_service_names_its_own_form() {
    run(async {
        let (t, a, form, svc, b) = feedback_world("fbown", &["bookings_forms"], Some("ann@example.test")).await;
        let own = t
            .insert(
                &a,
                "Form",
                json!({"title": "About your facial", "kind": "Survey", "access": "Public", "survey_metric": "NPS", "metric_question": "nps",
            "questions": [{"key": "nps", "label": "Recommend?", "question_type": "nps"}]}),
            )
            .await;
        t.act(&a, "Form", uid(&own), "publish", json!({})).await;
        t.update(&a, "BookingService", svc, json!({"bfo_feedback_form": sid(&own)})).await;
        t.act(&a, "Booking", b, "complete", json!({})).await;
        let inv = invitations(&t, b).await;
        assert_eq!(inv.len(), 1);
        assert_eq!(inv[0]["form"], json!(sid(&own)), "the service's, not the settings' {form}");
    });
}

#[test]
fn a_refused_survey_never_stops_completion() {
    run(async {
        let (t, a, form, _svc, b) = feedback_world("fbrefused", &["bookings_forms"], Some("ann@example.test")).await;
        t.act(&a, "Form", form, "close", json!({})).await;
        t.act(&a, "Booking", b, "complete", json!({})).await;
        assert_eq!(t.get("Booking", b).await["status"], json!("Completed"));
        assert!(invitations(&t, b).await.is_empty());
    });
}

#[test]
fn no_guest_address_no_survey() {
    run(async {
        let (t, a, _form, _svc, b) = feedback_world("fbnomail", &["bookings_forms"], None).await;
        t.update(&a, "Booking", b, json!({"guest_phone": "+44 7700 900123"})).await;
        t.act(&a, "Booking", b, "complete", json!({})).await;
        assert!(invitations(&t, b).await.is_empty());
    });
}

#[test]
fn without_the_forms_connector_completing_is_as_before() {
    run(async {
        let (t, a, _form, _svc, b) = feedback_world("fbbare", &[], Some("ann@example.test")).await;
        t.act(&a, "Booking", b, "complete", json!({})).await;
        assert_eq!(t.get("Booking", b).await["status"], json!("Completed"));
        assert!(invitations(&t, b).await.is_empty());
    });
}

// ───────────── M3-rest ─────────────

/// A spa taking 50% deposits through a manual Payments account (`account` set on the settings when `with_account`):
/// the kit, the admin at a screen, the account, the service and a cashier who marks money received.
async fn deposit_world(slug: &str, extra: &[&str], with_account: bool) -> (T, Ctx, Uuid, Uuid, Ctx) {
    let mut all = vec!["payments", "bookings_payments"];
    all.extend_from_slice(extra);
    let t = boot(slug, &all).await;
    let stepped = |c: Ctx| Ctx { proof: ferrum_kernel::controls::Proof::Person { at: Some(Utc::now()), staff: true }, ..c };
    let a = stepped(at_screen(&t.k, &t.admin).await);
    let inr = t.find_one("Currency", json!({"code": "INR"})).await;
    let cid = uid(&t.insert(&a, "Company", json!({"company_name": format!("{slug} Spa"), "abbr": slug.to_uppercase(), "default_currency": inr["id"]})).await);
    let bank = t.find_one("Account", json!({"account_name": "Primary Bank", "company": cid.to_string()})).await;
    let account = uid(&t
        .insert(
            &a,
            "PaymentAccount",
            json!({"account_name": "Bank transfer", "company": cid.to_string(), "currency": inr["id"], "capture": "Automatic",
            "clearing_account": bank["id"], "instructions": "Pay to account 12345"}),
        )
        .await);
    run_jobs(&t.k).await;
    let cashier = stepped(at_screen(&t.k, &t.user(&format!("cashier@{slug}.test"), &["Payments Manager"]).await).await);
    let group = t.find_one("ItemGroup", json!({"group_name": "Services"})).await;
    let nos = t.find_one("Uom", json!({"uom_name": "Nos"})).await;
    let item = uid(&t
        .insert(&a, "Item", json!({"item_code": "FACIAL", "item_name": "Facial", "item_group": group["id"], "stock_uom": nos["id"], "is_stock_item": false}))
        .await);
    let mut settings = json!({"company": cid.to_string(), "public_page": true, "min_notice_minutes": 0, "max_advance_days": 60, "slot_interval_minutes": 30});
    if with_account {
        settings["bpay_payment_account"] = json!(account.to_string());
    }
    t.insert(&a, "BookingSettings", settings).await;
    let every: Vec<Value> = WEEK.iter().map(|d| json!({"weekday": d, "start_time": "09:00", "end_time": "18:00"})).collect();
    let mira = t
        .insert(&a, "BookingStaff", json!({"display_name": "Mira", "email": format!("mira@{slug}.test"), "time_zone": "Asia/Kolkata", "working_hours": every}))
        .await;
    let svc = uid(&t
        .insert(
            &a,
            "BookingService",
            json!({"service_name": "Facial", "duration_minutes": 60, "price": "1000", "item": item.to_string(), "location_type": "In Person",
            "staff": [{"staff": sid(&mira)}], "bpay_deposit_percent": "50"}),
        )
        .await);
    (t, a, account, svc, cashier)
}

fn deposit_body(svc: Uuid, hhmm: &str) -> Value {
    let ist: Tz = "Asia/Kolkata".parse().unwrap();
    let day = Utc::now().with_timezone(&ist).date_naive() + Duration::days(3);
    json!({"service": svc.to_string(), "start_time": rfc(local(ist, day, hhmm)), "name": "Guest", "email": "guest@example.test"})
}

#[test]
fn without_payments_a_deposit_service_is_not_bookable_online() {
    run(async {
        let (t, _a, _account, svc, _cashier) = deposit_world("nopay", &["no_payment_use"], true).await;
        let refused = t.site("POST", "/book", Some(deposit_body(svc, "10:00"))).await;
        assert!(refused.is_err(), "the deposit cannot be asked for: the booking is refused, {refused:?}");
        let none = "select count(*) from e_booking where tenant_id = $1 and $2::uuid is null";
        assert_eq!(t.scalar(none, None).await, 0, "no booking is left");
        assert_eq!(t.scalar("select count(*) from e_sales_invoice where tenant_id = $1 and $2::uuid is null", None).await, 0, "no invoice");
        assert_eq!(t.scalar("select count(*) from e_payment_intent where tenant_id = $1 and $2::uuid is null", None).await, 0, "no payment");
        // Not the same case: with no payment account named, the service books without a deposit, as the field says.
        let (t2, _a2, _account2, svc2, _c2) = deposit_world("noacct", &[], false).await;
        let v = t2.book(deposit_body(svc2, "10:00")).await.expect("booked");
        assert_eq!(v["booking"]["status"], json!("Confirmed"));
    });
}

#[test]
fn deposits_read_payments_only_through_its_operations() {
    run(async {
        // B1: the deposit's account and payment are Payments' records, read through its operations. Without the uses of
        // its read operations the gate refuses them, so a deposit cannot be asked for and the booking is refused (a read
        // of Payments' table would have gone through).
        let (t, _a, _account, svc, _cashier) = deposit_world("noread", &["no_payment_read"], true).await;
        assert!(t.site("POST", "/book", Some(deposit_body(svc, "10:00"))).await.is_err(), "Payments' account is not read past its operation");
        assert_eq!(t.scalar("select count(*) from e_booking where tenant_id = $1 and $2::uuid is null", None).await, 0);
        // With them, the same booking waits for its deposit, and the guest's page reads the payment through the gate.
        let (t, _a, _account, svc, _cashier) = deposit_world("read", &[], true).await;
        let v = t.book(deposit_body(svc, "10:00")).await.expect("booked");
        assert_eq!((v["booking"]["status"].clone(), v["booking"]["deposit"]["status"].clone()), (json!("Pending"), json!("Initiated")));
    });
}

#[test]
fn paid_after_the_hold_for_a_taken_slot_is_refunded_once() {
    run(paid_late_for_a_taken_slot(true));
}

#[test]
fn paid_after_the_hold_for_a_taken_slot_without_a_grant_is_being_returned() {
    run(paid_late_for_a_taken_slot(false));
}

/// B2: a guest's deposit arrives after the hold released the time, and another booking took it meanwhile. The whole
/// deposit goes back once (`deposit-late-refund:{booking}`), the slot stays the other's, and the guest is told: "being
/// returned" while the refund waits for a person in Payments (no grant), "refunded" only once Payments reads it back as
/// gone. A second delivery of the payment's events changes nothing.
async fn paid_late_for_a_taken_slot(grant: bool) {
    let (t, a, account, svc, cashier) = deposit_world(if grant { "lategrant" } else { "latenogrant" }, &[], true).await;
    if grant {
        t.insert(
            &a,
            "PaymentGrant",
            json!({"app": "bookings", "may": "Approve Its Refunds", "account": account.to_string(), "up_to": "1000", "per_day": "5000"}),
        )
        .await;
    }
    let settings = uid(&t.find_one("BookingSettings", json!({})).await);
    t.update(&a, "BookingSettings", settings, json!({"bpay_hold_minutes": 30})).await;
    let v = t.book(deposit_body(svc, "10:00")).await.expect("booked");
    let late = uid(&t.find_one("Booking", json!({"number": v["booking"]["number"]})).await);
    t.maintain(Utc::now() + Duration::minutes(31)).await;
    assert_eq!(t.get("Booking", late).await["status"], json!("Expired"), "the hold ran out: the time goes back");
    // Someone else books the freed time at the desk.
    let start = t.get("Booking", late).await["start_time"].clone();
    let other = uid(&t.insert(&a, "Booking", json!({"service": svc.to_string(), "start_time": start, "guest_name": "Walk-in"})).await);
    assert_eq!(t.get("Booking", other).await["status"], json!("Confirmed"));
    // Then the late money arrives.
    let pi: Uuid = t.get("Booking", late).await["bpay_payment"].as_str().unwrap().parse().unwrap();
    t.act(&cashier, "PaymentIntent", pi, "mark_received", json!({"amount": "300", "reference": "TRF-LATE"})).await;
    run_jobs(&t.k).await;
    while t.k.dispatch_outbox_once().await.unwrap() > 0 {}
    t.maintain(Utc::now()).await;
    let refunds = "select count(*) from e_payment_refund where tenant_id = $1 and intent = $2";
    assert_eq!(t.scalar(refunds, Some(pi)).await, 1, "the whole deposit goes back, once");
    let b = t.get("Booking", late).await;
    assert_eq!(b["status"], json!("Expired"), "not restored: its time is taken");
    assert_eq!(dec_of(&b["bpay_kept"]), "0");
    let o = t.get("Booking", other).await;
    assert_eq!((o["status"].clone(), o["start_time"].clone()), (json!("Confirmed"), start), "the slot stays the other's");
    let refund = t.get("PaymentRefund", b["bpay_refund"].as_str().unwrap().parse().unwrap()).await;
    assert_eq!(dec_of(&refund["amount"]), "300");
    let gone = ["Sent", "Succeeded"].contains(&refund["status"].as_str().unwrap_or_default());
    let told = t.texts("select template from message_send where tenant_id = $1 and record_id = $2 and channel = 'email' order by created_at", Some(late)).await;
    if grant {
        assert_ne!(refund["status"], json!("Requested"), "approved by Bookings within its grant");
    } else {
        assert_eq!(refund["status"], json!("Requested"), "no grant: it waits for a person in Payments");
        assert!(!gone);
    }
    // Told "refunded" only when the money has left; until then "being returned".
    assert_eq!(b["last_change"], json!(if gone { "Refunded" } else { "Returning" }));
    assert!(told.contains(&(if gone { "bookings.guest_refunded" } else { "bookings.guest_returning" }).to_string()), "{told:?}");
    if !gone {
        assert!(!told.contains(&"bookings.guest_refunded".to_string()), "never told refunded while it waits: {told:?}");
    }
    // The events and the upkeep again (each event is claimed once; the upkeep reads the payment): nothing more.
    while t.k.dispatch_outbox_once().await.unwrap() > 0 {}
    t.maintain(Utc::now()).await;
    assert_eq!(t.scalar(refunds, Some(pi)).await, 1, "still one refund");
    let again =
        t.texts("select template from message_send where tenant_id = $1 and record_id = $2 and channel = 'email' order by created_at", Some(late)).await;
    assert_eq!(again.len(), told.len(), "told once");
}

#[test]
fn a_ten_minute_hold_still_takes_a_deposit() {
    run(async {
        let (t, a, account, svc, cashier) = deposit_world("tenmin", &[], true).await;
        {
            // The account's provider keeps a payment page open at least half an hour.
            let mut tx = t.k.db.tenant_tx(t.tenant).await.unwrap();
            sqlx::query("update e_payment_account set min_page_minutes = 30 where tenant_id = $1 and id = $2")
                .bind(t.tenant)
                .bind(account)
                .execute(&mut *tx)
                .await
                .unwrap();
            tx.commit().await.unwrap();
        }
        let settings = uid(&t.find_one("BookingSettings", json!({})).await);
        t.update(&a, "BookingSettings", settings, json!({"bpay_hold_minutes": 10})).await;
        let booked = Utc::now();
        let v = t.book(deposit_body(svc, "10:00")).await.expect("booked");
        let b = uid(&t.find_one("Booking", json!({"number": v["booking"]["number"]})).await);
        let pi: Uuid = t.get("Booking", b).await["bpay_payment"].as_str().unwrap().parse().unwrap();
        let p = t.get("PaymentIntent", pi).await;
        assert!(instant(&p["expires_at"]) >= booked + Duration::minutes(30), "the page lives as long as the provider needs: {}", p["expires_at"]);
        t.maintain(Utc::now() + Duration::minutes(11)).await;
        assert_eq!(t.get("Booking", b).await["status"], json!("Expired"), "the booking's own hold is ten minutes");
        t.act(&cashier, "PaymentIntent", pi, "mark_received", json!({"amount": "500", "reference": "TRF-10"})).await;
        while t.k.dispatch_outbox_once().await.unwrap() > 0 {}
        assert_eq!(t.get("Booking", b).await["status"], json!("Confirmed"), "paid while the page was open, its time still free: restored");
    });
}
