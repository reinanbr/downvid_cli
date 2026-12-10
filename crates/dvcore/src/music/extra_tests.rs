// Tests ported from the Go `music` package (`music_test.go`) that the
// unit tests in `music.rs` do not cover. This file is the body of a
// `#[cfg(test)]` module declared inside `music/mod.rs` (it uses
// private items such as `normalize` and `variant_penalty`):
//
//     #[cfg(test)]
//     mod extra_tests;

use crate::music::*;

#[test]
fn clean_and_split_real_titles() {
    let cases = [
        (
            "Rick Astley - Never Gonna Give You Up (Official Music Video)",
            ("Rick Astley", "Never Gonna Give You Up"),
        ),
        (
            "Anitta \u{2013} Envolver [Official Video] [4K]",
            ("Anitta", "Envolver"),
        ),
        ("Coldplay - Yellow (Lyrics)", ("Coldplay", "Yellow")),
        (
            "Mar\u{ed}lia Mendon\u{e7}a | Infiel - Videoclipe Oficial",
            ("Mar\u{ed}lia Mendon\u{e7}a", "Infiel"),
        ),
    ];
    for (input, (artist, title)) in cases {
        let got = split_artist_title(&clean_title(input));
        assert_eq!(
            got,
            Some((artist.to_string(), title.to_string())),
            "{input:?}"
        );
    }
}

#[test]
fn clean_title_keeps_meaningful_suffixes() {
    assert_eq!(
        clean_title("Song (Live at Wembley)"),
        "Song (Live at Wembley)"
    );
}

#[test]
fn normalize_and_variant_penalty() {
    assert_eq!(normalize("Beyonc\u{e9} (feat. JAY-Z)"), "beyonce");
    assert_ne!(
        variant_penalty("Never Gonna Give You Up (Live)", "Never Gonna Give You Up"),
        0.0,
        "live version not penalized"
    );
    assert_eq!(
        variant_penalty("Song (Live)", "Song (Live)"),
        0.0,
        "requested live version penalized"
    );
}

#[test]
fn candidates_exclude_other_renditions() {
    let js = br#"{"entries":[
        {"id":"a","url":"https://music.youtube.com/watch?v=a","title":"Never Gonna Give You Up (Pianoforte)"},
        {"id":"b","url":"https://music.youtube.com/watch?v=b","title":"Never Gonna Give You Up"},
        {"id":"c","url":"https://music.youtube.com/watch?v=c","title":"Together Forever"}]}"#;
    let m = Meta {
        title: "Never Gonna Give You Up".into(),
        artist: "Rick Astley".into(),
        ..Meta::default()
    };
    // The "Pianoforte" rendition is a different recording: excluded.
    assert_eq!(
        candidates(js, &m, 3).expect("candidates"),
        vec!["https://music.youtube.com/watch?v=b".to_string()]
    );
}

// Network tests of the Go package (run with DV_NET=1 there): ignored here.

#[test]
#[ignore = "network: iTunes/Deezer/Spotify"]
fn net_resolve_and_links() {
    let b = Basic {
        title: "Rick Astley - Never Gonna Give You Up (Official Music Video)".into(),
        uploader: "Rick Astley".into(),
        duration: 213.0,
        thumbnail: "https://i.ytimg.com/vi/x/maxresdefault.jpg".into(),
        ..Basic::default()
    };
    let m = resolve(&b, None);
    assert!(
        !m.album.is_empty() && m.cover_square && !m.isrc.is_empty(),
        "expected album, square cover and ISRC (iTunes + Deezer): {m:?}"
    );
    for link in [
        "https://open.spotify.com/track/4cOdK2wGLETKBW3PvgPWqT?si=x",
        "https://www.deezer.com/br/track/14408104",
    ] {
        let lm = from_link(link).unwrap_or_else(|e| panic!("{link}: {e}"));
        assert!(!search_url(&lm).is_empty());
    }
}

#[test]
#[ignore = "network: iTunes/Deezer"]
fn net_no_match_keeps_full_title() {
    let b = Basic {
        title: "Big Buck Bunny 60fps 4K - Official Blender Foundation Short Film".into(),
        uploader: "Blender".into(),
        duration: 635.0,
        ..Basic::default()
    };
    let m = resolve(&b, None);
    assert_eq!(
        m.title,
        "Big Buck Bunny 60fps 4K - Official Blender Foundation Short Film"
    );
    assert_eq!(m.artist, "Blender");
}

#[test]
#[ignore = "network: iTunes/Deezer"]
fn net_music_context_keeps_split() {
    // A remix uploaded by a non-artist channel: no catalog match (duration).
    let mut b = Basic {
        title: "Peter Schilling - Major Tom (Coming Home) (Culture Shock Remix)".into(),
        uploader: "Memory Lane".into(),
        duration: 372.0,
        ..Basic::default()
    };
    let m = resolve(&b, None);
    assert_eq!(
        m.artist, "Memory Lane",
        "outside music context the channel should stay the artist: {m:?}"
    );
    b.music_context = true;
    let m = resolve(&b, None);
    assert_eq!(m.artist, "Peter Schilling");
    assert_eq!(m.title, "Major Tom (Coming Home) (Culture Shock Remix)");
}
