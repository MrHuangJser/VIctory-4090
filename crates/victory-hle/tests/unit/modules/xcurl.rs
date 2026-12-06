use super::*;

fn taken(p: *mut c_char) -> String {
    let s = text(p).unwrap().to_string_lossy().into_owned();
    curl_free(p.cast());
    s
}

#[test]
fn every_export_of_the_library_is_served() {
    assert_eq!(module().exports.len(), 61);
}

#[test]
fn transfers_fail_to_resolve_and_say_so() {
    assert_eq!(curl_global_init(3), CURLE_OK);
    let e = curl_easy_init();
    let mut errors = [0u8; CURL_ERROR_SIZE];
    assert_eq!(curl_easy_setopt(e, CURLOPT_ERRORBUFFER, errors.as_mut_ptr() as usize), CURLE_OK);
    assert_eq!(curl_easy_setopt(e, CURLOPT_PRIVATE, 0x77), CURLE_OK);
    assert_eq!(curl_easy_setopt(e, CURLOPT_URL, c"https://example.com/x".as_ptr() as usize), CURLE_OK);
    assert_eq!(curl_easy_setopt(e, 13, 30), CURLE_OK, "a timeout");
    assert_eq!(curl_easy_perform(e), CURLE_COULDNT_RESOLVE_HOST);
    assert!(CStr::from_bytes_until_nul(&errors).unwrap().to_bytes().starts_with(b"Could not resolve host"));
    let (mut private, mut code, mut effective) = (0usize, 9 as c_long, std::ptr::null::<c_char>());
    assert_eq!(curl_easy_getinfo(e, CURLINFO_PRIVATE, (&raw mut private).cast()), CURLE_OK);
    assert_eq!(curl_easy_getinfo(e, CURLINFO_LONG + 2, (&raw mut code).cast()), CURLE_OK);
    assert_eq!(curl_easy_getinfo(e, CURLINFO_EFFECTIVE_URL, (&raw mut effective).cast()), CURLE_OK);
    assert_eq!((private, code), (0x77, 0));
    assert_eq!(text(effective).unwrap().to_bytes(), b"https://example.com/x");
    let copy = curl_easy_duphandle(e);
    assert_eq!(curl_easy_getinfo(copy, CURLINFO_PRIVATE, (&raw mut private).cast()), CURLE_OK);
    assert_eq!(private, 0x77);
    curl_easy_cleanup(copy);
    curl_easy_cleanup(e);
    assert!(!curl_easy_strerror(CURLE_COULDNT_RESOLVE_HOST).is_null());
}

#[test]
fn multi_handles_report_each_transfer_done() {
    let m = curl_multi_init();
    let (a, b) = (curl_easy_init(), curl_easy_init());
    assert_eq!(curl_multi_add_handle(m, a), CURLM_OK);
    assert_eq!(curl_multi_add_handle(m, b), CURLM_OK);
    assert_eq!(curl_multi_add_handle(m, a), CURLM_ADDED_ALREADY);
    let mut running = 9;
    assert_eq!(curl_multi_perform(m, &mut running), CURLM_OK);
    assert_eq!(running, 0);
    let mut left = 9;
    let mut seen = Vec::new();
    loop {
        let msg = curl_multi_info_read(m, &mut left);
        if msg.is_null() {
            break;
        }
        // SAFETY: valid until the next call.
        let msg = unsafe { *msg };
        assert_eq!((msg.msg, msg.result as c_int), (CURLMSG_DONE, CURLE_COULDNT_RESOLVE_HOST));
        seen.push(msg.easy);
    }
    assert_eq!((seen, left), (vec![a, b], 0));
    let mut ready = 9;
    assert_eq!(curl_multi_poll(m, std::ptr::null(), 0, 1000, &mut ready), CURLM_OK);
    assert_eq!(ready, 0);
    assert_eq!(curl_multi_perform(m, &mut running), CURLM_OK, "nothing new");
    assert!(curl_multi_info_read(m, &mut left).is_null());
    assert_eq!(curl_multi_remove_handle(m, a), CURLM_OK);
    assert_eq!(curl_multi_cleanup(m), CURLM_OK);
    curl_easy_cleanup(a);
    curl_easy_cleanup(b);
    assert_eq!(size_of::<Message>(), 24);
}

#[test]
fn lists_escapes_and_urls_work() {
    let list = curl_slist_append(std::ptr::null_mut(), c"Accept: */*".as_ptr());
    let list = curl_slist_append(list, c"X-Two: 2".as_ptr());
    // SAFETY: the list just made.
    unsafe {
        assert_eq!(text((*list).data).unwrap().to_bytes(), b"Accept: */*");
        assert_eq!(text((*(*list).next).data).unwrap().to_bytes(), b"X-Two: 2");
    }
    curl_slist_free_all(list);

    assert_eq!(taken(curl_easy_escape(std::ptr::null_mut(), c"a b/é".as_ptr(), 0)), "a%20b%2F%C3%A9");
    let mut n = 0;
    assert_eq!(taken(curl_easy_unescape(std::ptr::null_mut(), c"a%20b%2f".as_ptr(), 0, &mut n)), "a b/");
    assert_eq!(n, 4);

    let u = curl_url();
    let input = c"https://user:pw@example.com:8443/a/b?q=1#top";
    assert_eq!(curl_url_set(u, URL, input.as_ptr(), 0), CURLUE_OK);
    let get = |what| {
        let mut out = std::ptr::null_mut();
        (curl_url_get(u, what, &mut out, 0), (!out.is_null()).then(|| taken(out)))
    };
    assert_eq!(get(5), (CURLUE_OK, Some("example.com".into())));
    assert_eq!(get(6), (CURLUE_OK, Some("8443".into())));
    assert_eq!(get(8), (CURLUE_OK, Some("q=1".into())));
    assert_eq!(get(URL), (CURLUE_OK, Some(input.to_str().unwrap().into())));
    assert_eq!(curl_url_set(u, 6, std::ptr::null(), 0), CURLUE_OK);
    assert_eq!(get(6), (15, None), "CURLUE_NO_PORT");
    assert_eq!(curl_url_set(u, URL, c"not a url".as_ptr(), 0), CURLUE_MALFORMED_INPUT);
    assert_eq!(get(42).0, CURLUE_UNKNOWN_PART);
    curl_url_cleanup(u);

    // SAFETY: a static.
    let info = unsafe { &*curl_version_info(5) };
    assert_eq!(text(info.version).unwrap().to_bytes(), b"7.76.0");
    // SAFETY: the protocol list is NULL-terminated.
    assert_eq!(text(unsafe { *info.protocols }).unwrap().to_bytes(), b"http");
}
