//! Sinfar's builder forms. Session cookies and form tokens live only in memory.
use mg_core::{ResRef, ResType};
use scraper::{Element, ElementRef, Html, Selector};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};
use std::time::Duration;
use url::Url;

const BASE: &str = "https://nwn.sinfar.net";
pub(super) const SESSION_EXPIRED: &str = "Sinfar requires a new sign-in";
type Result<T> = std::result::Result<T, String>;
const AREA_FILES: [(ResType, &str); 2] = [(ResType::ARE, "are"), (ResType::GIT, "git")];

#[derive(Default)]
pub(super) struct AreaSnapshot {
    pub(super) are: Option<Vec<u8>>,
    pub(super) git: Option<Vec<u8>>,
}

impl AreaSnapshot {
    fn resource(&self, ty: ResType) -> Option<&[u8]> {
        self.get(ty).as_deref()
    }

    fn get(&self, ty: ResType) -> &Option<Vec<u8>> {
        match ty {
            ResType::ARE => &self.are,
            ResType::GIT => &self.git,
            _ => unreachable!("only ARE and GIT are snapshotted"),
        }
    }

    fn put(&mut self, ty: ResType, bytes: Vec<u8>) {
        match ty {
            ResType::ARE => self.are = Some(bytes),
            ResType::GIT => self.git = Some(bytes),
            _ => unreachable!("only ARE and GIT are snapshotted"),
        }
    }
}

fn sel(css: &str) -> Selector {
    Selector::parse(css).expect("constant selector")
}
fn text_of(e: ElementRef<'_>) -> String {
    e.text().collect::<Vec<_>>().join(" ").trim().to_owned()
}
fn portal_url(base: &Url, href: &str) -> Result<Url> {
    let u = base.join(href).map_err(|_| "Invalid portal link")?;
    if u.origin() != base.origin() || !u.username().is_empty() || u.password().is_some() {
        return Err("Unexpected portal origin".into());
    }
    Ok(u)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Erf {
    pub id: u64,
    pub prefixes: Vec<String>,
    pub writable: bool,
}

struct Listed {
    erf: Erf,
    upload: Option<Upload>,
}

struct Upload {
    action: Url,
    fields: Vec<(String, String)>,
    file: String,
}

fn signed_in(doc: &Html) -> bool {
    doc.select(&sel("#btn_logout")).next().is_some()
}

fn list_page(html: &str, base: &Url, upload_id: Option<u64>) -> Result<(Vec<Listed>, Option<Url>)> {
    let doc = Html::parse_document(html);
    if !signed_in(&doc) {
        return Err(SESSION_EXPIRED.into());
    }
    let mut uploads = Vec::new();
    for table in doc.select(&sel("table.erf_table")) {
        let upload_selector = sel("form[name=erf_upload]");
        let mut forms = table.select(&upload_selector);
        let form = forms.next();
        let row = table
            .select(&sel("tr"))
            .find(|r| {
                let headings: Vec<_> = r.select(&sel("th")).map(text_of).collect();
                headings.windows(2).any(|h| {
                    h[0].eq_ignore_ascii_case("ID")
                        && matches!(h[1].to_ascii_lowercase().as_str(), "prefix" | "prefixes")
                })
            })
            .and_then(|r| r.next_sibling_element())
            .ok_or("Cannot read the ERF prefix row")?;
        let cells: Vec<_> = row.select(&sel("td")).map(text_of).collect();
        let id = cells.first().and_then(|s| s.parse::<u64>().ok()).ok_or("Invalid ERF ID")?;
        let prefixes: Vec<_> = cells
            .get(1)
            .ok_or("Missing ERF prefix")?
            .split(|c: char| c == ',' || c == ';' || c.is_whitespace())
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase)
            .collect();
        let erf = Erf { id, prefixes, writable: form.is_some() };
        let upload = if upload_id == Some(id) {
            if forms.next().is_some() {
                return Err(
                    "Sinfar shows multiple upload forms for this ERF. Upload skipped.".into()
                );
            }
            form.map(|form| upload_form(base, form, id)).transpose()?
        } else {
            None
        };
        uploads.push(Listed { erf, upload });
    }
    let next = doc
        .select(&sel(".sinfar_pager a[href]"))
        .find(|a| text_of(*a).eq_ignore_ascii_case("Next"))
        .map(|a| portal_url(base, a.attr("href").unwrap()))
        .transpose()?;
    Ok((uploads, next))
}

const NO_MERGE: &str = "Could not confirm the portal's Merge option. Upload skipped.";

fn field_name(input: ElementRef<'_>) -> Result<&str> {
    let name = input.attr("name").unwrap_or_default();
    if name.is_empty()
        || !name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err("Unexpected field name on the Sinfar upload form. Upload skipped.".into());
    }
    Ok(name)
}

// Read the wire value from the live labeled radio. A checked Replace radio is
// the browser's default and must never contribute a field to our request.
fn merge_radio<'a>(form: ElementRef<'a>) -> Result<(&'a str, &'a str)> {
    let mut merge = None;
    let mut replace = None;
    let label_selector = sel("label");
    for radio in form
        .select(&sel("input"))
        .filter(|e| e.attr("type").is_some_and(|t| t.eq_ignore_ascii_case("radio")))
    {
        let mut labels = form
            .select(&label_selector)
            .filter(|label| match label.attr("for") {
                Some(id) => radio.attr("id") == Some(id),
                None => radio.ancestors().any(|a| a.id() == label.id()),
            })
            .map(text_of);
        let label = labels.next().ok_or(NO_MERGE)?;
        if labels.next().is_some() || radio.attr("form").is_some() {
            return Err(NO_MERGE.into());
        }
        let name = field_name(radio)?;
        // HTML radios submit "on" if value is absent. An explicit empty value
        // is distinct, and valid when the Replace choice submits a different value.
        let value = radio.attr("value").unwrap_or("on");
        let choice = if label.eq_ignore_ascii_case("Merge") {
            if radio.attr("disabled").is_some()
                || radio
                    .ancestors()
                    .filter_map(ElementRef::wrap)
                    .any(|e| e.value().name() == "fieldset" && e.attr("disabled").is_some())
                || value.trim().eq_ignore_ascii_case("replace")
            {
                return Err(NO_MERGE.into());
            }
            &mut merge
        } else if label.eq_ignore_ascii_case("Replace") {
            &mut replace
        } else {
            return Err(NO_MERGE.into());
        };
        if choice.replace((name, value)).is_some() {
            return Err(NO_MERGE.into());
        }
    }
    match (merge, replace) {
        (Some((name, value)), Some((other_name, other_value)))
            if name == other_name && !value.trim().eq_ignore_ascii_case(other_value.trim()) =>
        {
            Ok((name, value))
        }
        _ => Err(NO_MERGE.into()),
    }
}

fn upload_form(base: &Url, form: ElementRef<'_>, id: u64) -> Result<Upload> {
    let raw_id = form.attr("erf_id").ok_or("Upload form has no ERF ID")?;
    if raw_id.parse::<u64>().ok() != Some(id) {
        return Err("ERF row and upload form identify different ERFs".into());
    }
    let action = portal_url(base, form.attr("action").ok_or("Missing upload action")?)?;
    let mut query = action.query_pairs();
    if action.path() != "/erf_update.php"
        || action.fragment().is_some()
        || !query
            .next()
            .is_some_and(|(key, val)| key == "erf_id" && val.parse::<u64>().ok() == Some(id))
        || query.next().is_some()
        || !form.attr("method").is_some_and(|s| s.eq_ignore_ascii_case("post"))
        || !form.attr("enctype").is_some_and(|s| s.eq_ignore_ascii_case("multipart/form-data"))
    {
        return Err("Unexpected Sinfar ERF upload target. Upload skipped.".into());
    }
    let (mode, merge) = merge_radio(form)?;
    if matches!(mode, "erf" | "erf_id") {
        return Err(NO_MERGE.into());
    }
    let mut fields = vec![(mode.to_owned(), merge.to_owned())];
    let mut names = HashSet::from([mode]);
    let mut file = None;
    for input in form.select(&sel("input[name], select[name], textarea[name], button[name]")) {
        let ty = input.attr("type").unwrap_or("text").to_ascii_lowercase();
        if input.attr("disabled").is_some()
            || matches!(ty.as_str(), "radio" | "submit" | "button" | "reset" | "image")
            || input.value().name() == "button"
        {
            continue;
        }
        let name = field_name(input)?;
        if !names.insert(name) || input.attr("form").is_some() {
            return Err(NO_MERGE.into());
        }
        match (input.value().name(), ty.as_str()) {
            ("input", "file") if name == "erf" => file = Some(name.to_owned()),
            ("input", "hidden") if name == "erf_id" && input.attr("value") == Some(raw_id) => {
                fields.push((name.to_owned(), raw_id.to_owned()));
            }
            ("input", "hidden") if matches!(name, "csrf_token" | "_token" | "csrf") => {
                fields.push((name.to_owned(), input.attr("value").unwrap_or_default().to_owned()));
            }
            // The builder form's optional upload log starts empty on each save.
            ("textarea", _)
                if text_of(input).is_empty()
                    && name
                        .to_ascii_lowercase()
                        .split(['_', '-'])
                        .any(|s| matches!(s, "log" | "comment" | "message")) =>
            {
                fields.push((name.to_owned(), String::new()))
            }
            _ => return Err(NO_MERGE.into()),
        }
    }
    Ok(Upload { action, fields, file: file.ok_or("Cannot find the ERF upload file field")? })
}

pub(super) struct Session {
    agent: ureq::Agent,
    origin: String,
}

fn body(mut res: ureq::http::Response<ureq::Body>) -> Result<String> {
    res.body_mut().with_config().limit(32 << 20).read_to_string().map_err(|e| e.to_string())
}

impl Session {
    pub(super) fn login(name: &str, password: &str) -> Result<Self> {
        Self::login_at(BASE, name, password)
    }
    pub(super) fn login_at(origin: &str, name: &str, password: &str) -> Result<Self> {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .https_only(origin.starts_with("https://"))
            .max_redirects(0)
            .timeout_global(Some(Duration::from_secs(90)))
            .build()
            .into();
        // The portal issues a guest session cookie when it serves its sign-in form.
        agent
            .get(format!("{origin}/loginform.php"))
            .call()
            .map_err(|e| format!("Sinfar login form: {e}"))?;
        let res = agent
            .post(format!("{origin}/login.php"))
            .send_form([("player_name", name), ("password", password), ("format", "json")])
            .map_err(|e| format!("Sinfar login: {e}"))?;
        let reply: serde_json::Value =
            serde_json::from_str(&body(res)?).map_err(|_| "Unexpected Sinfar login reply")?;
        if !(reply["type"].as_i64() == Some(0) || reply["type"].as_str() == Some("0")) {
            return Err("Sinfar declined the player name or password".into());
        }
        Ok(Self { agent, origin: origin.to_owned() })
    }
    pub(super) fn logout(&self) {
        let _ = self.agent.post(format!("{}/logout.php", self.origin)).send_empty();
    }
    fn get(&self, url: &Url) -> Result<String> {
        body(self.agent.get(url.as_str()).call().map_err(|e| e.to_string())?)
    }
    pub(super) fn erfs(&self) -> Result<Vec<Erf>> {
        let mut next = Some(Url::parse(&format!("{}/erf/list", self.origin)).unwrap());
        let mut seen = HashSet::new();
        let mut erfs = BTreeMap::new();
        while let Some(url) = next {
            if url.path() != "/erf/list" || !seen.insert(url.clone()) || seen.len() > 512 {
                return Err("Invalid ERF list pagination".into());
            }
            let (forms, more) = list_page(&self.get(&url)?, &url, None)?;
            for form in forms {
                erfs.insert(form.erf.id, form.erf);
            }
            next = more;
        }
        Ok(erfs.into_values().collect())
    }

    pub(super) fn publish(
        &self,
        erf: &Erf,
        area: &str,
        archive: &[u8],
        local_before: &AreaSnapshot,
    ) -> Result<String> {
        let url =
            Url::parse(&format!("{}/erf/list?search_type=id&search_value={}", self.origin, erf.id))
                .unwrap();
        let (forms, _) = list_page(&self.get(&url)?, &url, Some(erf.id))?;
        let form = forms
            .into_iter()
            .find(|f| f.erf.id == erf.id && matches_area(&f.erf, area))
            .and_then(|f| f.upload)
            .ok_or("The account no longer has write access to this prefix")?;
        let prefix = area_prefix(area)?;
        let limit = archive.len() as u64 + (16 << 20);
        let portal_before = self.snapshot_area(erf.id, area, limit, local_before);
        let boundary = format!("Moonglow{:016x}{:016x}", fastrand::u64(..), fastrand::u64(..));
        let mut data = Vec::new();
        for (k, v) in &form.fields {
            data.extend_from_slice(
                format!(
                    "--{boundary}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n"
                )
                .as_bytes(),
            );
        }
        data.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{}\"; filename=\"{prefix}.erf\"\r\nContent-Type: application/octet-stream\r\n\r\n",form.file).as_bytes());
        data.extend_from_slice(archive);
        data.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        let reply = body(
            self.agent
                .post(form.action.as_str())
                .header("Content-Type", format!("multipart/form-data; boundary={boundary}"))
                .send(data.as_slice())
                .map_err(|e| format!("Upload request: {e}"))?,
        )?;
        let message = upload_result(&reply, erf.id)?;
        let lower = message.to_ascii_lowercase();
        if ["failed", "permission denied", "not allowed", "invalid file", "access denied"]
            .iter()
            .any(|s| lower.contains(s))
        {
            return Err(format!("Sinfar upload: {message}"));
        }

        // A 200 response is also used for rejected/partial imports. Verify the two saved
        // resources before asking the live world to reload anything.
        let instance_update = lower.contains("updating the instances... done!");
        let retained = self
            .verify_area(erf.id, area, archive, instance_update, local_before, &portal_before)
            .map_err(|e| {
                format!("Upload sent. {e} Reload was skipped. Portal report: {message}")
            })?;
        let upload = match retained {
            Some(fields) => format!(
                "Uploaded {prefix}.erf in Merge mode. Sinfar kept existing portal values ({fields})."
            ),
            None => format!("Upload verified ({prefix}.erf, Merge mode)."),
        };
        let resources =
            Url::parse(&format!("{}/res_list.php?erf_id={}", self.origin, erf.id)).unwrap();
        let html = self
            .get(&resources)
            .map_err(|e| format!("{upload} Could not read the reload control: {e}"))?;
        let name = reload_name(&html, area).ok_or_else(|| {
            format!("{upload} Sinfar offers no reload control for this area and account.")
        })?;
        let answer = body(
            self.agent
                .post(format!("{}/reload_area.php", self.origin))
                .send_form([("name", name.as_str()), ("erfId", &erf.id.to_string())])
                .map_err(|e| format!("{upload} Reload request: {e}"))?,
        )?;
        if !answer.trim().is_empty() {
            if answer.contains('<') {
                return Err(format!("{upload} Sinfar returned a page to the reload request."));
            }
            return Err(format!(
                "{upload} Sinfar reload response: {}",
                answer.trim().chars().take(400).collect::<String>()
            ));
        }
        Ok(format!("{upload} Sinfar accepted the area reload request."))
    }

    fn download_area(&self, id: u64, area: &str, ext: &str, limit: u64) -> Result<Vec<u8>> {
        let url = format!("{}/res_download.php?erf_id={id}&res_name={area}.{ext}", self.origin);
        self.agent
            .get(url)
            .call()
            .map_err(|e| e.to_string())?
            .body_mut()
            .with_config()
            .limit(limit)
            .read_to_vec()
            .map_err(|e| e.to_string())
    }

    fn snapshot_area(
        &self,
        id: u64,
        area: &str,
        limit: u64,
        needed: &AreaSnapshot,
    ) -> AreaSnapshot {
        let Ok(resref) = ResRef::from_str(area) else {
            return AreaSnapshot::default();
        };
        let mut snapshot = AreaSnapshot::default();
        for (requested, ext) in AREA_FILES {
            if needed.resource(requested).is_none() || snapshot.resource(requested).is_some() {
                continue;
            }
            // A missing baseline still permits an exact post-upload comparison.
            let Ok(download) = self.download_area(id, area, ext, limit) else { continue };
            let Ok(payload) = area_download(&download, limit) else { continue };
            for (ty, ext) in AREA_FILES {
                if needed.resource(ty).is_some()
                    && snapshot.resource(ty).is_none()
                    && let Ok(Some(bytes)) = downloaded_resource(&payload, resref, ty, ext, limit)
                {
                    snapshot.put(ty, bytes.into_owned());
                }
            }
        }
        snapshot
    }

    fn verify_area(
        &self,
        id: u64,
        area: &str,
        archive: &[u8],
        instance_update: bool,
        local_before: &AreaSnapshot,
        portal_before: &AreaSnapshot,
    ) -> Result<Option<String>> {
        let erf = mg_erf::Erf::read(archive).map_err(|e| e.to_string())?;
        let resref = mg_core::ResRef::from_str(area).map_err(|e| e.to_string())?;
        let mut retained = Vec::new();
        let mut verify = |ty, ext, remote: &[u8]| -> Result<()> {
            let local = erf
                .get(&resref, ty)
                .ok_or("Incomplete local area archive")?
                .map_err(|e| e.to_string())?;
            let before = ImportBaseline {
                local: local_before.resource(ty),
                portal: portal_before.resource(ty),
            };
            if let Some(fields) = compare_resource(&local, remote, instance_update, before)
                .map_err(|e| {
                    format!("The portal copy of {area}.{ext} differs from the save: {e}")
                })?
            {
                retained.push(format!(".{ext} {fields}"));
            }
            Ok(())
        };
        for (ty, ext) in AREA_FILES {
            let limit = archive.len() as u64 + (16 << 20);
            let remote = self.download_area(id, area, ext, limit)?;
            let remote = area_download(&remote, limit)?;
            let contained = |ty, ext| downloaded_resource(&remote, resref, ty, ext, limit);
            let payload = contained(ty, ext)?
                .ok_or_else(|| format!("The portal download contains no {area}.{ext}."))?;
            verify(ty, ext, &payload)?;
            if ty == mg_core::ResType::ARE
                && let Some(git) = contained(mg_core::ResType::GIT, "git")?
            {
                verify(mg_core::ResType::GIT, "git", &git)?;
                break;
            }
        }
        Ok((!retained.is_empty()).then(|| retained.join("; ")))
    }
}

// The portal sends its upload report to the parent frame via ShowERFResult.
fn upload_result(html: &str, expected: u64) -> Result<String> {
    let bad = "Sinfar did not acknowledge this ERF upload. Check ERF history before retrying.";
    let (_, call) = html.split_once("ShowERFResult(").ok_or(bad)?;
    let (id, tail) = call.split_once(',').ok_or(bad)?;
    let id = id.trim().trim_matches(['\'', '"']).parse::<u64>().map_err(|_| bad)?;
    if id != expected {
        return Err(bad.into());
    }
    let mut chars = tail.trim_start().chars();
    let quote = chars.next().ok_or(bad)?;
    if !matches!(quote, '\'' | '"') {
        return Err(bad.into());
    }
    let mut msg = String::new();
    while let Some(c) = chars.next() {
        if c == quote {
            return Ok(msg.chars().take(1000).collect());
        }
        if c == '\\' {
            let next = chars.next().ok_or(bad)?;
            msg.push(match next {
                'n' | 'r' => ' ',
                c => c,
            });
        } else {
            msg.push(c)
        }
    }
    Err(bad.into())
}

// Sinfar's area download is a 7z containing one prefix-named ERF.
fn area_download(bytes: &[u8], limit: u64) -> Result<Cow<'_, [u8]>> {
    if !bytes.starts_with(b"7z\xbc\xaf\x27\x1c") {
        if [b"ARE ".as_slice(), b"GIT ", b"ERF V1.0", b"PK\x03\x04"]
            .iter()
            .any(|magic| bytes.starts_with(magic))
        {
            return Ok(Cow::Borrowed(bytes));
        }
        let first = bytes.trim_ascii_start();
        return Err(if first.starts_with(b"<") {
            "Sinfar returned a web page instead of an area download. Check the portal sign-in."
        } else {
            "Sinfar returned an unrecognized area download format."
        }
        .into());
    }
    let error = |e| format!("Could not read the portal's 7z archive: {e}.");
    let mut reader = sevenz_rust2::ArchiveReader::new(
        std::io::Cursor::new(bytes),
        sevenz_rust2::Password::empty(),
    )
    .map_err(error)?;
    reader.set_thread_count(1);
    let meta = reader.archive();
    let unpacked = meta.blocks.iter().try_fold(0u64, |sum, b| sum.checked_add(b.get_unpack_size()));
    if unpacked.is_none_or(|size| size > limit) {
        return Err("The portal's unpacked 7z archive exceeds the download limit.".into());
    }
    let mut erfs = meta.files.iter().filter(|f| {
        !f.is_directory()
            && !f.is_anti_item()
            && f.name().rsplit_once('.').is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("erf"))
    });
    let entry = erfs.next().ok_or("The portal's 7z archive contains no ERF.")?;
    if erfs.next().is_some() {
        return Err("The portal's 7z archive contains multiple ERFs.".into());
    }
    if entry.size() > limit {
        return Err("The portal's unpacked ERF exceeds the download limit.".into());
    }
    let name = entry.name().to_owned();
    let inner = reader.read_file(&name).map_err(error)?;
    if !inner.starts_with(b"ERF V1.0") {
        return Err("The file inside the portal's 7z archive is not a valid ERF.".into());
    }
    Ok(Cow::Owned(inner))
}

// The resource download can contain one GFF or the area pair in an archive.
fn downloaded_resource<'a>(
    bytes: &'a [u8],
    name: mg_core::ResRef,
    ty: mg_core::ResType,
    ext: &str,
    limit: u64,
) -> Result<Option<std::borrow::Cow<'a, [u8]>>> {
    use std::{
        borrow::Cow,
        io::{Cursor, Read},
    };
    if bytes.starts_with(b"ERF V1.0") {
        let erf = mg_erf::Erf::read(bytes).map_err(|e| e.to_string())?;
        return erf.get(&name, ty).transpose().map_err(|e| e.to_string());
    }
    if bytes.starts_with(b"PK\x03\x04") {
        let mut zip = zip::ZipArchive::new(Cursor::new(bytes)).map_err(|e| e.to_string())?;
        let filename = format!("{name}.{ext}");
        let Some(index) = zip
            .file_names()
            .position(|f| f.rsplit('/').next().is_some_and(|n| n.eq_ignore_ascii_case(&filename)))
        else {
            return Ok(None);
        };
        let file = zip.by_index(index).map_err(|e| e.to_string())?;
        if file.size() > limit {
            return Err("Downloaded resource exceeds the size limit".into());
        }
        let mut data = Vec::new();
        file.take(limit + 1).read_to_end(&mut data).map_err(|e| e.to_string())?;
        if data.len() as u64 > limit {
            return Err("Downloaded resource exceeds the size limit".into());
        }
        return Ok(Some(Cow::Owned(data)));
    }
    let filetype = if ty == mg_core::ResType::ARE { b"ARE " } else { b"GIT " };
    Ok(bytes.starts_with(filetype).then_some(Cow::Borrowed(bytes)))
}

#[derive(Clone, Copy, Default)]
struct ImportBaseline<'a> {
    local: Option<&'a [u8]>,
    portal: Option<&'a [u8]>,
}

fn normalize_order(s: &mut mg_gff::Struct) {
    s.fields.sort_by(|x, y| x.label.as_bytes().cmp(y.label.as_bytes()));
    for field in &mut s.fields {
        match &mut field.value {
            mg_gff::Value::Struct(s) => normalize_order(s),
            mg_gff::Value::List(list) => list.iter_mut().for_each(normalize_order),
            mg_gff::Value::LocString(text) => {
                // Portal imports can reorder variants. Stable sorting preserves
                // which value is selected first if a key occurs more than once.
                text.strings.sort_by_key(|(key, _)| *key);
            }
            _ => {}
        }
    }
}

fn difference_summary(a: &mg_gff::Gff, b: &mg_gff::Gff) -> String {
    let differences = mg_gff::diff(a, b, 7);
    let mut fields: Vec<_> = differences
        .iter()
        .take(6)
        .map(|difference| match difference.split_once(": ") {
            Some((path, detail)) if !path.is_empty() && detail.contains(" != ") => path,
            _ => difference.as_str(),
        })
        .collect();
    if differences.len() > fields.len() {
        fields.push("…");
    }
    fields.join(", ")
}

const SOUND_BLUEPRINT_FIELDS: &[&str] = &[
    "LocName",
    "Tag",
    "Positional",
    "Priority",
    "Sounds",
    "Volume",
    "Continuous",
    "Looping",
    "Interval",
    "IntervalVrtn",
    "VolumeVrtn",
];
const PLACEABLE_BLUEPRINT_FIELDS: &[&str] = &[
    "AnimationState",
    "Description",
    "Fort",
    "HP",
    "Hardness",
    "HasInventory",
    "ItemList",
    "KeyName",
    "KeyRequired",
    "LocName",
    "Locked",
    "OnDamaged",
    "OnHeartbeat",
    "OnInvDisturbed",
    "OpenLockDC",
    "Plot",
    "PortraitId",
    "Ref",
    "Tag",
    "Useable",
    "VarTable",
    "Will",
];

fn same_blueprint(a: &mg_gff::Struct, b: &mg_gff::Struct) -> bool {
    a.id == b.id
        && a.resref("TemplateResRef")
            .is_some_and(|r| !r.is_empty() && Some(r) == b.resref("TemplateResRef"))
}

fn same_instance(a: &mg_gff::Struct, b: &mg_gff::Struct, position: &[&str; 3]) -> bool {
    same_blueprint(a, b)
        && position.iter().all(|label| a.get(label).is_some() && a.get(label) == b.get(label))
}

fn unique_match(
    list: &[mg_gff::Struct],
    mut matches: impl FnMut(&mg_gff::Struct) -> bool,
) -> Option<&mg_gff::Struct> {
    let mut matching = list.iter().filter(|row| matches(row));
    let instance = matching.next()?;
    matching.next().is_none().then_some(instance)
}

fn unique_instance<'a>(
    list: &'a [mg_gff::Struct],
    current: &mg_gff::Struct,
    position: &[&str; 3],
) -> Option<&'a mg_gff::Struct> {
    unique_match(list, |other| same_instance(current, other, position))
}

fn previous_instance<'a>(
    previous: &'a [mg_gff::Struct],
    saved: &[mg_gff::Struct],
    current: &mg_gff::Struct,
    position: &[&str; 3],
) -> Option<&'a mg_gff::Struct> {
    // Match a moved instance by a tag unique within its blueprint. Compare
    // tags within one side because Sinfar can assign its own blueprint tag.
    if let Some(tag) = current.string("Tag").filter(|tag| !tag.is_empty()) {
        let matches = |other: &mg_gff::Struct| {
            same_blueprint(current, other) && other.string("Tag") == Some(tag)
        };
        if unique_match(saved, matches).is_some()
            && let Some(row) = unique_match(previous, matches)
        {
            return Some(row);
        }
    }
    unique_instance(previous, current, position)
}

fn xdata_rows(object: &mg_gff::Struct) -> impl Iterator<Item = &mg_gff::Struct> {
    object
        .list("VarTable")
        .into_iter()
        .flatten()
        .filter(|var| var.string("Name").is_some_and(|name| name.eq_ignore_ascii_case(b"XDATA")))
}

fn remove_retained_blueprint_values(
    a: &mut mg_gff::Gff,
    b: &mut mg_gff::Gff,
    before: ImportBaseline<'_>,
) -> Vec<String> {
    let (Some(mut local_before), Some(mut portal_before)) = (
        before.local.and_then(|bytes| mg_gff::Gff::read(bytes).ok()),
        before.portal.and_then(|bytes| mg_gff::Gff::read(bytes).ok()),
    ) else {
        return Vec::new();
    };
    if local_before.file_type != *b"GIT " || portal_before.file_type != *b"GIT " {
        return Vec::new();
    }
    normalize_order(&mut local_before.root);
    normalize_order(&mut portal_before.root);
    let sound_fields = SOUND_BLUEPRINT_FIELDS
        .iter()
        .copied()
        .chain(["Active", "MaxDistance", "MinDistance"])
        .collect::<Vec<_>>();
    let mut retained = Vec::new();
    for (name, position, fields) in [
        ("Placeable List", ["X", "Y", "Z"], PLACEABLE_BLUEPRINT_FIELDS),
        ("SoundList", ["XPosition", "YPosition", "ZPosition"], sound_fields.as_slice()),
    ] {
        let (Some(saved), Some(remote), Some(old_local), Some(old_portal)) = (
            a.root.list_mut(name),
            b.root.list_mut(name),
            local_before.root.list(name),
            portal_before.root.list(name),
        ) else {
            continue;
        };
        for index in 0..saved.len().min(remote.len()) {
            let (left, right) = (&saved[index], &remote[index]);
            if left == right
                || !same_instance(left, right, &position)
                || unique_instance(saved, left, &position).is_none()
                || unique_instance(remote, right, &position).is_none()
            {
                continue;
            }
            let (Some(previous_edit), Some(previous_import)) = (
                previous_instance(old_local, saved, left, &position),
                previous_instance(old_portal, remote, right, &position),
            ) else {
                continue;
            };
            let (left, right) = (&mut saved[index], &mut remote[index]);
            for &label in fields {
                let (l, r) = (left.get(label), right.get(label));
                if l == r || l != previous_edit.get(label) || r != previous_import.get(label) {
                    continue;
                }
                // A variable table can be restored by a blueprint. XDATA is an
                // instance edit, so every XDATA entry still has to match.
                if label == "VarTable" && !xdata_rows(left).eq(xdata_rows(right)) {
                    continue;
                }
                if [&*left, &*right, previous_edit, previous_import].iter().any(|row| {
                    row.fields
                        .iter()
                        .filter(|field| field.label.as_bytes() == label.as_bytes())
                        .nth(1)
                        .is_some()
                }) {
                    continue;
                }
                left.remove(label);
                right.remove(label);
                retained.push(format!("/{name}[{index}]/{label}"));
            }
        }
    }
    retained
}

fn retained_area_tag(
    local: &mg_gff::Struct,
    portal: &mg_gff::Struct,
    before: ImportBaseline<'_>,
) -> bool {
    fn tag(area: &mg_gff::Struct) -> Option<&[u8]> {
        let mut fields = area.fields.iter().filter(|field| field.label.as_bytes() == b"Tag");
        match (&fields.next()?.value, fields.next()) {
            (mg_gff::Value::String(value), None) => Some(value),
            _ => None,
        }
    }
    let unchanged = |current: &mg_gff::Struct, prior: Option<&[u8]>| {
        let Some(current_tag) = tag(current) else { return false };
        prior
            .and_then(|bytes| mg_gff::Gff::read(bytes).ok())
            .is_some_and(|gff| gff.file_type == *b"ARE " && tag(&gff.root) == Some(current_tag))
    };
    unchanged(local, before.local) && unchanged(portal, before.portal)
}

fn compare_resource(
    local: &[u8],
    portal: &[u8],
    instance_update: bool,
    before: ImportBaseline<'_>,
) -> Result<Option<String>> {
    if local == portal {
        return Ok(None);
    }
    let mut a = mg_gff::Gff::read(local).map_err(|e| format!("unreadable saved GFF ({e})"))?;
    let mut b = mg_gff::Gff::read(portal).map_err(|e| format!("unreadable portal GFF ({e})"))?;
    // Sinfar can omit the root ARE save counter, whose value changes as the area is saved.
    if a.file_type == *b"ARE "
        && b.file_type == *b"ARE "
        && a.root.dword("Version").is_some()
        && b.root.get("Version").is_none()
    {
        a.root.remove("Version");
    }
    normalize_order(&mut a.root);
    normalize_order(&mut b.root);
    if a == b {
        return Ok(None);
    }
    if a.file_type == *b"ARE "
        && b.file_type == *b"ARE "
        && a.root.get("Tag") != b.root.get("Tag")
        && retained_area_tag(&a.root, &b.root, before)
    {
        a.root.remove("Tag");
        b.root.remove("Tag");
        if a == b {
            return Ok(Some("1 field /Tag".into()));
        }
    }
    if instance_update && a.file_type == *b"GIT " && b.file_type == *b"GIT " {
        let retained = remove_retained_blueprint_values(&mut a, &mut b, before);
        if a == b {
            let count = retained.len();
            let paths = retained.iter().take(6).map(String::as_str).collect::<Vec<_>>().join(", ");
            let tail = if count > 6 { ", …" } else { "" };
            let noun = if count == 1 { "field" } else { "fields" };
            return Ok(Some(format!("{count} {noun} including {paths}{tail}")));
        }
        // Keep support for established sound imports when the area has no
        // prior local GIT (such as the first upload of a new area).
        if before.local.is_none() {
            let detail = difference_summary(&a, &b);
            if let (Some(saved), Some(remote)) =
                (a.root.list_mut("SoundList"), b.root.list_mut("SoundList"))
            {
                for (left, right) in saved.iter_mut().zip(remote.iter_mut()) {
                    if left
                        .resref("TemplateResRef")
                        .is_some_and(|r| !r.is_empty() && Some(r) == right.resref("TemplateResRef"))
                    {
                        for &label in SOUND_BLUEPRINT_FIELDS {
                            if let (Some(x), Some(y)) = (left.get(label), right.get(label))
                                && x.field_type() == y.field_type()
                            {
                                left.remove(label);
                                right.remove(label);
                            }
                        }
                    }
                }
            }
            if a == b {
                return Ok(Some(detail));
            }
        }
    }
    Err(difference_summary(&a, &b))
}

fn reload_name(html: &str, area: &str) -> Option<String> {
    let doc = Html::parse_document(html);
    if !signed_in(&doc) {
        return None;
    }
    doc.select(&sel("[onclick],a[href]")).find_map(|el| {
        let script = el.attr("onclick").or_else(|| el.attr("href")?.strip_prefix("javascript:"))?;
        let js = script.trim().trim_end_matches(';');
        let (_, args) = js.strip_prefix("reloadArea(")?.strip_suffix(')')?.split_once(',')?;
        let arg = args.trim().trim_matches(['\'', '"']);
        let stem = arg.strip_suffix(".are").or_else(|| arg.strip_suffix(".git")).unwrap_or(arg);
        stem.eq_ignore_ascii_case(area).then(|| arg.to_owned())
    })
}

pub(super) fn area_prefix(area: &str) -> Result<&str> {
    if !area.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')) {
        return Err("Invalid area resref".into());
    }
    area.split_once('_')
        .filter(|(prefix, rest)| !prefix.is_empty() && !rest.is_empty())
        .map(|(prefix, _)| prefix)
        .ok_or_else(|| "The area needs a Sinfar prefix followed by an underscore.".into())
}

fn matches_area(erf: &Erf, area: &str) -> bool {
    area_prefix(area)
        .is_ok_and(|prefix| erf.prefixes.iter().any(|p| p.eq_ignore_ascii_case(prefix)))
}

pub(super) fn destination<'a>(erfs: &'a [Erf], area: &str) -> Result<&'a Erf> {
    area_prefix(area)?;
    let mut matched = erfs.iter().filter(|e| e.writable && matches_area(e, area));
    let erf = matched.next().ok_or("No writable ERF matches the area prefix")?;
    if matched.next().is_some() {
        return Err("Multiple writable ERFs match the area prefix".into());
    }
    Ok(erf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    const PUBLIC: &str = r#"<table class="erf_table"><tr><th>ID</th><th>Prefix</th></tr><tr><td>45</td><td>public</td></tr><tr><td><form action="/erf_download.php"></form></td></tr></table>"#;
    const WRITABLE: &str = r#"<table class="erf_table game_structure"><tr><th>General</th><th>ID</th><th>Prefix</th><th>Owner</th></tr>
        <tr><td>1059</td><td>atcg</td><td>owner</td></tr>
        <tr><td><form method="post" enctype="multipart/form-data" name="erf_upload" erf_id="1059" action="/erf_update.php?erf_id=1059">
        <label><input type="radio" name="strategy" value="R" checked>Replace</label>
        <label><input type="radio" name="strategy" value="M">Merge</label>
        <input type="file" name="erf"><div>Log: <textarea name="log"></textarea></div><input type="submit" value="Upload"></form></td></tr></table>"#;
    const AUTH: &str = "<input id='btn_logout'>";
    const AREA: &str = "atcg_stellarnurs";

    #[test]
    fn only_a_unique_writable_prefix_is_a_destination() {
        let base = Url::parse(&format!("{BASE}/erf/list")).unwrap();
        let html = format!(
            "{AUTH}{PUBLIC}{WRITABLE}<div class='sinfar_pager'><a href='?page=2'>Next</a></div>"
        );
        let (forms, next) = list_page(&html, &base, None).unwrap();
        let erfs: Vec<_> = forms.into_iter().map(|f| f.erf).collect();
        assert_eq!(next.unwrap().query(), Some("page=2"));
        assert_eq!(destination(&erfs, AREA).unwrap().id, 1059);
        assert!(destination(&erfs, "atcgx_room").is_err());
        assert!(destination(&[erfs[1].clone(), erfs[1].clone()], AREA).is_err());
        assert_eq!(erfs.len(), 2);
        assert!(destination(&erfs, "public_area").is_err());
        assert!(list_page(PUBLIC, &base, None).is_err());
        assert!(
            list_page(
                &html.replace("/erf_update.php", "https://example.org/upload"),
                &base,
                Some(1059)
            )
            .is_err()
        );
        assert!(upload_result("parent.ShowERFResult(7,'ok')", 1059).is_err());
    }

    #[test]
    fn sinfar_reads_the_merge_value_from_the_group_even_when_replace_is_checked() {
        let base = Url::parse(BASE).unwrap();
        let radio = r#"<label><input type="radio" name="strategy" value="M">Merge</label>"#;
        for value in ["0", "1", "merge", ""] {
            let form = WRITABLE.replace(r#"value="R""#, r#"value="other""#).replace(radio,
                &format!(r#"<input id="choice" type="radio" name="strategy" value="{value}"><label for="choice"> Merge </label>"#));
            let (mut rows, _) = list_page(&format!("{AUTH}{form}"), &base, Some(1059)).unwrap();
            let upload = rows.pop().unwrap().upload.unwrap();
            assert_eq!(
                upload.fields,
                [("strategy".to_owned(), value.to_owned()), ("log".to_owned(), String::new())]
            );
            assert_eq!(upload.action.path(), "/erf_update.php");
            assert_eq!(upload.file, "erf");
        }
    }

    #[test]
    fn sinfar_refuses_missing_ambiguous_disabled_and_conflicting_merge_controls() {
        let base = Url::parse(BASE).unwrap();
        let radio = r#"<label><input type="radio" name="strategy" value="M">Merge</label>"#;
        for markup in [
            WRITABLE.replace(radio, ""),
            WRITABLE.replace(radio, &format!("{radio}{radio}")),
            WRITABLE.replace(radio, &format!("<fieldset disabled>{radio}</fieldset>")),
            WRITABLE.replace(r#"value="M""#, r#"disabled value="M""#),
            WRITABLE.replace(r#"value="M""#, r#"value="R""#),
            WRITABLE.replace(r#"value="M""#, r#"value="replace""#),
            WRITABLE.replace(radio, &radio.replace("strategy", "other")),
            WRITABLE
                .replace("</form>", r#"<input type="hidden" name="strategy" value="R"></form>"#),
            WRITABLE
                .replace("</form>", r#"<input type="hidden" name="replace_all" value="1"></form>"#),
            WRITABLE.replace("?erf_id=1059", "?erf_id=1059&amp;strategy=R"),
        ] {
            let html = format!("{AUTH}{markup}");
            // Listing a builder's ERFs is still available when an upload is unsafe.
            assert!(list_page(&html, &base, None).unwrap().0[0].erf.writable);
            assert!(list_page(&html, &base, Some(1059)).is_err(), "{markup}");
        }
    }

    #[test]
    fn sinfar_stops_before_post_when_the_live_form_only_offers_replace() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            drop(listener);
            let mut reader = BufReader::new(&socket);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert!(line.starts_with("GET /erf/list?search_type=id&search_value=1059 "));
            loop {
                line.clear();
                if reader.read_line(&mut line).unwrap() == 0 || line.trim().is_empty() {
                    break;
                }
            }
            let html = format!("{AUTH}{}", WRITABLE.replace(">Merge</label>", ">Replace</label>"));
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
                html.len()
            )
            .unwrap();
        });
        let s = Session { origin, agent: ureq::Agent::new_with_defaults() };
        let erf = Erf { id: 1059, prefixes: vec!["atcg".into()], writable: true };
        assert_eq!(s.publish(&erf, AREA, b"", &AreaSnapshot::default()).unwrap_err(), NO_MERGE);
        server.join().unwrap();
    }

    const BUNDLED_AREA: &[u8] = include_bytes!("../tests/fixtures/sinfar-area.7z");

    #[test]
    fn sinfar_distinguishes_unreadable_downloads_from_missing_resources() {
        assert!(area_download(b"<html>Please Login</html>", 4096).unwrap_err().contains("sign-in"));
        assert!(area_download(b"unknown", 4096).unwrap_err().contains("unrecognized"));
        assert!(area_download(&BUNDLED_AREA[..20], 4096).unwrap_err().contains("7z"));
        assert!(area_download(BUNDLED_AREA, 128).unwrap_err().contains("limit"));
        let erf = area_download(BUNDLED_AREA, 4096).unwrap();
        let other = mg_core::ResRef::from_str("atcg_other").unwrap();
        assert!(
            downloaded_resource(&erf, other, mg_core::ResType::ARE, "are", 4096).unwrap().is_none()
        );
    }

    #[test]
    fn sinfar_reports_gameplay_changes_after_area_version_normalization() {
        let mut local = mg_gff::Gff::new(*b"ARE ");
        let mut remote = mg_gff::Gff::new(*b"ARE ");
        for counter in [7, 130, 131] {
            local.root.set("Version", mg_gff::Value::Dword(counter));
            compare_resource(
                &local.to_bytes().unwrap(),
                &remote.to_bytes().unwrap(),
                true,
                ImportBaseline::default(),
            )
            .unwrap();
        }
        let saved = local.to_bytes().unwrap();
        remote.root.set("Width", mg_gff::Value::Int(2));
        assert!(
            compare_resource(&saved, &remote.to_bytes().unwrap(), true, ImportBaseline::default())
                .unwrap_err()
                .contains("Width")
        );
        remote.root.remove("Width");
        remote.root.set("Version", mg_gff::Value::Dword(6));
        assert!(
            compare_resource(&saved, &remote.to_bytes().unwrap(), true, ImportBaseline::default())
                .unwrap_err()
                .contains("Version")
        );
        remote.root.remove("Version");
        local.root.set("Version", mg_gff::Value::Int(130));
        assert!(
            compare_resource(
                &local.to_bytes().unwrap(),
                &remote.to_bytes().unwrap(),
                true,
                ImportBaseline::default()
            )
            .is_err()
        );
        local.root.set("Version", mg_gff::Value::Dword(130));
        local.file_type = *b"GIT ";
        remote.file_type = *b"GIT ";
        assert!(
            compare_resource(
                &local.to_bytes().unwrap(),
                &remote.to_bytes().unwrap(),
                true,
                ImportBaseline::default()
            )
            .is_err()
        );
    }

    #[test]
    fn sinfar_accepts_reordered_localized_text_and_reports_changed_placeable_values() {
        use mg_core::{LocString, LocStringKey, StrRef};
        use mg_gff::{Gff, Struct, Value};

        let variants =
            [(LocStringKey(0), b"Main Hall".to_vec()), (LocStringKey(2), b"Grand hall".to_vec())];
        let git = |strings, hardness| {
            let mut git = Gff::new(*b"GIT ");
            let mut placeable = Struct::new(9);
            placeable.set("LocName", Value::LocString(LocString { strref: StrRef::NONE, strings }));
            placeable.set("Hardness", Value::Byte(hardness));
            git.root.set("Placeable List", Value::List(vec![placeable]));
            git.to_bytes().unwrap()
        };
        let local = git(variants.to_vec(), 35);
        let mut reordered = variants.to_vec();
        reordered.reverse();
        assert_eq!(
            compare_resource(&local, &git(reordered.clone(), 35), true, ImportBaseline::default()),
            Ok(None)
        );
        assert_eq!(
            compare_resource(&local, &git(reordered.clone(), 0), true, ImportBaseline::default()),
            Err("/Placeable List[0]/Hardness".to_string())
        );
        reordered[0].1 = b"New hall".to_vec();
        assert_eq!(
            compare_resource(&local, &git(reordered, 35), true, ImportBaseline::default()),
            Err("/Placeable List[0]/LocName".to_string())
        );

        let repeated = vec![variants[0].clone(), (variants[0].0, b"Other hall".to_vec())];
        let mut reversed = repeated.clone();
        reversed.reverse();
        assert_eq!(
            compare_resource(
                &git(repeated, 35),
                &git(reversed, 35),
                true,
                ImportBaseline::default()
            ),
            Err("/Placeable List[0]/LocName".to_string())
        );
    }

    #[derive(PartialEq, Clone, Copy)]
    enum PortalSound {
        Empty,
        SessionExpired,
        SessionExpiredAgain,
        Missing,
        Updated,
        Moved,
        BuilderMovedSound,
        BuilderMoveLost,
        RetainedPlaceable,
        LostPlaceableEdit,
        LostXdataEdit,
        RetainedAreaTag,
        LostAreaTagEdit,
        LostTileEdit,
    }

    fn upload_fixture(sound_copy: PortalSound, bundled: bool) {
        upload_fixture_with(sound_copy, bundled, |origin, archive, before| {
            let client = Session::login_at(origin, "Builder", "A&B")?;
            let erfs = client.erfs()?;
            client.publish(destination(&erfs, AREA)?, AREA, archive, before)
        });
    }

    fn upload_fixture_with(
        sound_copy: PortalSound,
        bundled: bool,
        upload: impl FnOnce(&str, &[u8], &AreaSnapshot) -> Result<String>,
    ) {
        let area = mg_core::ResRef::from_str(AREA).unwrap();
        let mut saved_area = mg_gff::Gff::new(*b"ARE ");
        let area_case = matches!(
            sound_copy,
            PortalSound::RetainedAreaTag | PortalSound::LostAreaTagEdit | PortalSound::LostTileEdit
        );
        let mut prior_are = None;
        let mut prior_portal_are = None;
        let mut imported_area = saved_area.clone();
        if area_case {
            let resource = |tag: &[u8], tile_id| {
                let mut area = mg_gff::Gff::new(*b"ARE ");
                area.root.set("Tag", mg_gff::Value::String(tag.to_vec()));
                let mut tile = mg_gff::Struct::new(1);
                tile.set("Tile_ID", mg_gff::Value::Int(tile_id));
                area.root.set("Tile_List", mg_gff::Value::List(vec![tile]));
                area
            };
            let local_tag = b"a_atcg_stellarnurs";
            let portal_tag = b"atcg_stellarnurs";
            let previous_tag: &[u8] = if sound_copy == PortalSound::LostAreaTagEdit {
                b"local_tag_before_rename"
            } else {
                local_tag
            };
            prior_are = Some(resource(previous_tag, 4).to_bytes().unwrap());
            prior_portal_are = Some(resource(portal_tag, 4).to_bytes().unwrap());
            saved_area = resource(local_tag, 21);
            let tile_id = if sound_copy == PortalSound::LostTileEdit { 4 } else { 21 };
            imported_area = resource(portal_tag, tile_id);
        }
        let are = imported_area.to_bytes().unwrap();
        saved_area.root.set("Version", mg_gff::Value::Dword(130));
        let mut git = mg_gff::Gff::new(*b"GIT ");
        let placeable = matches!(
            sound_copy,
            PortalSound::RetainedPlaceable
                | PortalSound::LostPlaceableEdit
                | PortalSound::LostXdataEdit
        );
        let builder_moved_sound =
            matches!(sound_copy, PortalSound::BuilderMovedSound | PortalSound::BuilderMoveLost);
        if placeable {
            let mut row = mg_gff::Struct::new(9);
            row.set("TemplateResRef", mg_gff::Value::ResRef(b"atcg_shield_cc1".to_vec()));
            row.set("Hardness", mg_gff::Value::Byte(35));
            for axis in ["X", "Y", "Z"] {
                row.set(axis, mg_gff::Value::Float(1.0));
            }
            let mut xdata = mg_gff::Struct::new(0);
            xdata.set("Name", mg_gff::Value::String(b"XDATA".to_vec()));
            xdata.set("Type", mg_gff::Value::Dword(3));
            xdata.set("Value", mg_gff::Value::String(b"1234".to_vec()));
            row.set("VarTable", mg_gff::Value::List(vec![xdata]));
            git.root.set("Placeable List", mg_gff::Value::List(vec![row]));
        } else if !matches!(
            sound_copy,
            PortalSound::Empty | PortalSound::SessionExpired | PortalSound::SessionExpiredAgain
        ) && !area_case
        {
            let mut sound = mg_gff::Struct::new(0);
            sound.set("TemplateResRef", mg_gff::Value::ResRef(b"atcg_jukebox".to_vec()));
            sound.set("Volume", mg_gff::Value::Byte(71));
            sound.set("XPosition", mg_gff::Value::Float(12.0));
            sound.set("YPosition", mg_gff::Value::Float(1.0));
            sound.set("ZPosition", mg_gff::Value::Float(0.0));
            sound.set("Tag", mg_gff::Value::String(b"S_ATCG_JUKEBOX_SFX".to_vec()));
            git.root.set("SoundList", mg_gff::Value::List(vec![sound]));
        }
        let mut local_before = git.clone();
        let mut remote = git.clone();
        if placeable {
            let saved = &mut local_before.root.list_mut("Placeable List").unwrap()[0];
            let imported = &mut remote.root.list_mut("Placeable List").unwrap()[0];
            imported.set("Hardness", mg_gff::Value::Byte(0));
            if sound_copy == PortalSound::LostPlaceableEdit {
                saved.set("Hardness", mg_gff::Value::Byte(30));
            }
            if sound_copy == PortalSound::LostXdataEdit {
                for row in [saved, imported] {
                    row.list_mut("VarTable").unwrap()[0]
                        .set("Value", mg_gff::Value::String(b"0000".to_vec()));
                }
            }
        }
        let mut portal_before = remote.clone();
        if builder_moved_sound {
            let imported = &mut remote.root.list_mut("SoundList").unwrap()[0];
            imported.set("Tag", mg_gff::Value::String(b"Atcg_Jukebox".to_vec()));
            imported.set("Volume", mg_gff::Value::Byte(127));
            portal_before = remote.clone();
            git.root.list_mut("SoundList").unwrap()[0].set("XPosition", mg_gff::Value::Float(14.0));
            if sound_copy == PortalSound::BuilderMovedSound {
                remote.root.list_mut("SoundList").unwrap()[0]
                    .set("XPosition", mg_gff::Value::Float(14.0));
            }
        }
        let prior_git =
            (placeable || builder_moved_sound).then(|| local_before.to_bytes().unwrap());
        let prior_portal_git = portal_before.to_bytes().unwrap();
        if matches!(sound_copy, PortalSound::Updated | PortalSound::Moved) {
            let sound = &mut remote.root.list_mut("SoundList").unwrap()[0];
            sound.set("Volume", mg_gff::Value::Byte(127));
            if sound_copy == PortalSound::Moved {
                sound.set("XPosition", mg_gff::Value::Float(30.0));
            }
            assert!(
                compare_resource(
                    &git.to_bytes().unwrap(),
                    &remote.to_bytes().unwrap(),
                    false,
                    ImportBaseline::default()
                )
                .is_err()
            );
        } else if sound_copy == PortalSound::Missing {
            remote.root.remove("SoundList");
        }
        let remote_git = remote.to_bytes().unwrap();
        let git = git.to_bytes().unwrap();
        let skip_reload = matches!(
            sound_copy,
            PortalSound::Missing
                | PortalSound::Moved
                | PortalSound::BuilderMoveLost
                | PortalSound::LostPlaceableEdit
                | PortalSound::LostXdataEdit
        );
        let skip_on_are =
            matches!(sound_copy, PortalSound::LostAreaTagEdit | PortalSound::LostTileEdit);
        let mut archive = mg_erf::ErfWriter::new(*b"ERF ");
        archive.add(area, mg_core::ResType::ARE, saved_area.to_bytes().unwrap()).unwrap();
        archive.add(area, mg_core::ResType::GIT, git.clone()).unwrap();
        let archive = archive.to_bytes().unwrap();
        let copy = archive.clone();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            // Ordered requests; a failed GIT check ends before the resource/reload page.
            let expiry_steps: &[i32] = match sound_copy {
                PortalSound::SessionExpired => &[12, -1, 0, 1, 2, 3],
                PortalSound::SessionExpiredAgain => &[12, -1, 0, 1, 2, 12],
                _ => &[3],
            };
            let steps = (-1..3)
                .chain(expiry_steps.iter().copied())
                .chain(area_case.then_some(11))
                .chain((placeable || builder_moved_sound).then_some(10))
                .chain(
                    4..if sound_copy == PortalSound::SessionExpiredAgain {
                        4
                    } else if skip_on_are {
                        6
                    } else if skip_reload {
                        7
                    } else {
                        9
                    },
                )
                .filter(|&step| !(bundled && step == 6));
            for step in steps {
                let (mut socket, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(&socket);
                let mut request = String::new();
                reader.read_line(&mut request).unwrap();
                let mut headers = String::new();
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line.trim().is_empty() {
                        break;
                    }
                    headers.push_str(&line);
                }
                let length = headers
                    .lines()
                    .filter_map(|s| s.split_once(':'))
                    .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                    .and_then(|(_, v)| v.trim().parse::<usize>().ok())
                    .unwrap_or_default();
                let mut data = vec![0; length];
                reader.read_exact(&mut data).unwrap();
                if step > 0 {
                    assert!(headers.contains("builder=test"), "{request} (cookie missing)");
                }
                if step == 0 {
                    assert!(headers.contains("guest=1"));
                }
                let (path,body)=match step {
                    -1=>("GET /loginform.php ",b"<form></form>".to_vec()),
                    0=>{assert!(String::from_utf8_lossy(&data).contains("password=A%26B"));("POST /login.php ",br#"{"type":0}"#.to_vec())}
                    1=>("GET /erf/list ",format!("{AUTH}{PUBLIC}<div class='sinfar_pager'><a href='?page=2'>Next</a></div>").into_bytes()),
                    2=>("GET /erf/list?page=2 ",format!("{AUTH}{WRITABLE}").into_bytes()),
                    3=>("GET /erf/list?search_type=id&search_value=1059 ",format!("{AUTH}{WRITABLE}").into_bytes()),
                    12=>("GET /erf/list?search_type=id&search_value=1059 ",PUBLIC.as_bytes().to_vec()),
                    4=>{
                        assert!(data.windows(copy.len()).any(|w|w==copy));
                        let form=String::from_utf8_lossy(&data);
                        assert_eq!(form.matches("name=\"strategy\"").count(), 1);
                        assert!(form.contains("name=\"strategy\"\r\n\r\nM\r\n"));
                        assert!(!form.contains("\r\n\r\nR\r\n"));
                        assert!(form.contains("name=\"erf\"; filename=\"atcg.erf\""));
                        ("POST /erf_update.php?erf_id=1059 ",b"<script>parent.ShowERFResult(1059,'Updating the instances... Done! Compiling the scripts... Done!')</script>".to_vec())
                    }
                    5=>("GET /res_download.php?erf_id=1059&res_name=atcg_stellarnurs.are ",if bundled {BUNDLED_AREA.to_vec()} else {are.clone()}),
                    6=>("GET /res_download.php?erf_id=1059&res_name=atcg_stellarnurs.git ",remote_git.clone()),
                    10=>("GET /res_download.php?erf_id=1059&res_name=atcg_stellarnurs.git ",prior_portal_git.clone()),
                    11=>("GET /res_download.php?erf_id=1059&res_name=atcg_stellarnurs.are ",prior_portal_are.clone().unwrap()),
                    7=>("GET /res_list.php?erf_id=1059 ",format!("{AUTH}<img onclick=\"reloadArea(this, 'atcg_stellarnurs.are')\">").into_bytes()),
                    _=>{assert_eq!(data,b"name=atcg_stellarnurs.are&erfId=1059");("POST /reload_area.php ",vec![])}
                };
                assert!(request.starts_with(path), "{request}");
                let cookie = match step {
                    -1 => "Set-Cookie: guest=1; Path=/\r\n",
                    0 => "Set-Cookie: builder=test; Path=/\r\n",
                    _ => "",
                };
                write!(
                    socket,
                    "HTTP/1.1 200 OK\r\n{cookie}Content-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .unwrap();
                socket.write_all(&body).unwrap();
            }
        });
        let result = upload(&origin, &archive, &AreaSnapshot { are: prior_are, git: prior_git });
        if sound_copy == PortalSound::SessionExpiredAgain {
            let error = result.unwrap_err();
            assert!(error.contains(SESSION_EXPIRED) && error.contains("Options"), "{error}");
        } else if skip_reload || skip_on_are {
            let error = result.unwrap_err();
            let path = match sound_copy {
                PortalSound::LostPlaceableEdit => "/Placeable List[0]/Hardness",
                PortalSound::LostXdataEdit => "/Placeable List[0]/VarTable[0]/Value",
                PortalSound::BuilderMoveLost => "/SoundList[0]/XPosition",
                PortalSound::LostAreaTagEdit => "/Tag",
                PortalSound::LostTileEdit => "/Tile_List[0]/Tile_ID",
                _ => "SoundList",
            };
            assert!(error.contains("Reload was skipped") && error.contains(path), "{error}");
        } else {
            let ack = result.unwrap();
            assert!(ack.contains("accepted") && ack.contains("atcg.erf"), "{ack}");
            assert_eq!(ack.contains("Signed in again"), sound_copy == PortalSound::SessionExpired);
            assert_eq!(
                ack.contains(".are 1 field /Tag"),
                sound_copy == PortalSound::RetainedAreaTag
            );
            assert_eq!(
                ack.contains("SoundList[0]/Volume"),
                matches!(sound_copy, PortalSound::Updated | PortalSound::BuilderMovedSound)
            );
            if sound_copy == PortalSound::BuilderMovedSound {
                assert!(ack.contains("SoundList[0]/Tag"), "{ack}");
            }
            assert_eq!(
                ack.contains("1 field including /Placeable List[0]/Hardness"),
                sound_copy == PortalSound::RetainedPlaceable
            );
        }
        server.join().unwrap();
    }
    #[test]
    fn sinfar_first_save_signs_in_with_the_saved_login_before_uploading_and_reloading() {
        upload_fixture_with(PortalSound::Empty, false, |origin, archive, _| {
            crate::sinfar::save_with_test_login(origin, archive)
        });
    }

    #[test]
    fn sinfar_renews_a_session_with_the_saved_login_and_uploads_the_same_save_once() {
        upload_fixture_with(PortalSound::SessionExpired, false, |origin, archive, _| {
            crate::sinfar::save_with_test_login(origin, archive)
        });
    }

    #[test]
    fn sinfar_stops_after_the_saved_login_retry_if_the_session_expires_again() {
        upload_fixture_with(PortalSound::SessionExpiredAgain, false, |origin, archive, _| {
            crate::sinfar::save_with_test_login(origin, archive)
        });
    }

    #[test]
    fn sinfar_reloads_tile_edits_when_the_existing_portal_tag_is_retained() {
        upload_fixture(PortalSound::RetainedAreaTag, false);
    }

    #[test]
    fn sinfar_blocks_reload_when_the_import_loses_an_area_tag_edit() {
        upload_fixture(PortalSound::LostAreaTagEdit, false);
    }

    #[test]
    fn sinfar_blocks_reload_when_the_import_loses_a_tile_edit_but_retains_the_portal_tag() {
        upload_fixture(PortalSound::LostTileEdit, false);
    }

    #[test]
    fn sinfar_reloads_when_a_placeable_keeps_a_proven_existing_blueprint_value() {
        upload_fixture(PortalSound::RetainedPlaceable, false);
    }

    #[test]
    fn sinfar_blocks_reload_when_the_import_loses_a_placeable_edit() {
        upload_fixture(PortalSound::LostPlaceableEdit, false);
    }

    #[test]
    fn sinfar_blocks_reload_when_the_import_loses_xdata() {
        upload_fixture(PortalSound::LostXdataEdit, false);
    }

    #[test]
    fn sinfar_upload_uses_the_login_cookie_and_reloads_after_both_resources_match() {
        upload_fixture(PortalSound::Empty, false)
    }
    #[test]
    fn sinfar_upload_verifies_a_7z_wrapped_erf_and_reloads_after_one_download() {
        upload_fixture(PortalSound::Empty, true)
    }
    #[test]
    fn sinfar_reloads_the_imported_sound_settings_after_the_prefix_erf_upload() {
        upload_fixture(PortalSound::Updated, false)
    }
    #[test]
    fn sinfar_reloads_a_builder_moved_sound_with_existing_portal_playback_values() {
        upload_fixture(PortalSound::BuilderMovedSound, false);
    }

    #[test]
    fn sinfar_blocks_reload_when_the_import_loses_a_builder_sound_move() {
        upload_fixture(PortalSound::BuilderMoveLost, false);
    }

    #[test]
    fn sinfar_does_not_match_a_moved_sound_by_an_ambiguous_tag() {
        use mg_gff::{Struct, Value};
        let row = |x| {
            let mut row = Struct::new(6);
            row.set("TemplateResRef", Value::ResRef(b"atcg_jukebox".to_vec()));
            row.set("Tag", Value::String(b"Atcg_Jukebox".to_vec()));
            row.set("XPosition", Value::Float(x));
            row.set("YPosition", Value::Float(1.0));
            row.set("ZPosition", Value::Float(0.0));
            row
        };
        let position = ["XPosition", "YPosition", "ZPosition"];
        let prior = [row(12.0), row(18.0)];
        let saved = [row(14.0), row(18.0)];
        assert!(previous_instance(&prior, &saved, &saved[0], &position).is_none());
        assert_eq!(previous_instance(&prior, &saved, &saved[1], &position), Some(&prior[1]));
    }

    #[test]
    fn sinfar_rejects_moved_instances_even_if_sound_properties_also_changed() {
        upload_fixture(PortalSound::Moved, false)
    }
    #[test]
    fn sinfar_upload_with_a_stale_git_does_not_reload() {
        upload_fixture(PortalSound::Missing, true)
    }
}
