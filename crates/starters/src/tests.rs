use super::*;

// Captured from the previous CLI file layout, including nested paths and
// notice files. Update these only alongside an intentional starter revision.
#[test]
fn existing_app_sources_are_byte_stable() -> Result<()> {
    for (recipe, public, count, digest) in [
        (
            Template::Static,
            false,
            7,
            "6e52e93044b567a1e1587e97f7e6fce0b4f84c6fd083b72959d001c6c6af167f",
        ),
        (
            Template::Static,
            true,
            7,
            "e3d7f9a9b66789c692c34bbbec07116d76318b0d2d50dfde1f5c85cede00f25c",
        ),
        (
            Template::Worker,
            false,
            5,
            "cb42e70f2e6bc7ebe8beeeccd0f69170bfa84cbf3ff49f679c3679592ec59563",
        ),
        (
            Template::Worker,
            true,
            5,
            "c1835cb307249850b72550aa157cec7fae3ba12a05e150981cb6ff07110468b6",
        ),
        (
            Template::Web,
            false,
            27,
            "47ae284f46ff8ac8da60cd7c57c2d87f0439157532b7abda878fc2281f76c522",
        ),
    ] {
        let files = render(recipe, "field-notes", public)?;
        assert_eq!(files.len(), count);
        assert_eq!(fingerprint(&files), format!("sha256:{digest}"));
        let doc = std::str::from_utf8(&files[DOCUMENT])?;
        assert_eq!(doc.contains("default: public"), public);
        assert!(doc.contains("name: 'field-notes'"));
        assert_ne!(
            fingerprint(&render(recipe, "notes-2", public)?),
            fingerprint(&files)
        );
    }
    Ok(())
}

#[test]
fn names_and_access_cannot_supply_extra_paths_or_documents() {
    for recipe in Template::ALL {
        for name in [
            "",
            "9x",
            "folder/other",
            "upperCase",
            "x-",
            "x\n",
            "../../x",
            "quote'",
            "not ok",
        ] {
            assert!(render(recipe, name, false).is_err());
        }
    }
    assert!(render(Template::Web, "notes", true).is_err());
}

#[test]
fn shared_prompts_keep_the_review_stops() -> Result<()> {
    for (text, hash) in [
        (
            SETUP.to_owned(),
            "33097f78452782366a99cd4b3a1229816c2cb61707092e9d81bd2e440408fe97",
        ),
        (
            build_prompt(None)?,
            "3db11cdc1b5da58206f868e3faf98f8c50dec5b35ddbcc217dd4f37d6bde63fb",
        ),
        (
            build_prompt(Some("  A shared reading list  "))?,
            "cabd54c0e4f91700978cfa010b3694561c5054b4509c8aa9c52865e334da8f62",
        ),
    ] {
        assert_eq!(hex::encode(Sha256::digest(text.as_bytes())), hash);
        for phrase in [
            "paste your key",
            "send your password",
            "give me the code",
            "https://",
        ] {
            assert!(!text.to_lowercase().contains(phrase));
        }
    }
    for value in [
        " ",
        "a@example.org",
        "go\nelsewhere",
        "https://example.org",
        &"多 ".repeat(100),
        &"a".repeat(33),
    ] {
        assert!(build_prompt(Some(value)).is_err());
    }
    Ok(())
}
