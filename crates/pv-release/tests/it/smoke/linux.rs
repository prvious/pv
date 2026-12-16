use std::process::Command;

use anyhow::Result;
use camino_tempfile::{Utf8TempDir, tempdir};
use insta::{assert_debug_snapshot, assert_snapshot};
use resources::TargetPlatform;

use super::{
    BACKING_RESOURCES, Payload, PostgresBuild, RecipeFixture, build_backing_resource,
    recipe_helper, run_php_build_recipe_smoke, run_postgres_build_recipe_smoke,
    run_postgres_smoke_fixture,
};
use crate::assert_command_success;

fn platforms() -> [(&'static str, &'static str); 2] {
    let arm = ("linux-arm64", "aarch64");
    let intel = ("linux-amd64", "x86_64");
    if cfg!(target_arch = "aarch64") {
        [arm, intel]
    } else {
        [intel, arm]
    }
}

fn build_elf_fixture(script: &str) -> Result<Utf8TempDir> {
    let directory = tempdir()?;
    let output = Command::new("/bin/sh")
        .args(["-euc", script])
        .current_dir(directory.path())
        .output()?;
    assert_command_success(&output, "ELF fixture compilation")?;
    Ok(directory)
}

#[test]
fn common_recipe_helper_validates_linux_openssl_prefix() -> Result<()> {
    let tempdir = build_elf_fixture(
        r#"mkdir -p valid/include/openssl valid/lib
printf '%s\n' 'fixture header' > valid/include/openssl/ssl.h
printf '%s\n' 'fixture license' > valid/LICENSE.txt
printf '%s\n' 'int crypto(void) { return 1; }' > crypto.c
printf '%s\n' 'int crypto(void); int ssl(void) { return crypto(); }' > ssl.c
cc -shared -fPIC crypto.c -Wl,-soname,libcrypto.so.3 -o valid/lib/libcrypto.so.3
cc -shared -fPIC ssl.c -Lvalid/lib -l:libcrypto.so.3 -Wl,-soname,libssl.so.3 '-Wl,-rpath,$ORIGIN' -o valid/lib/libssl.so.3
cp -R valid missing-library
rm missing-library/lib/libssl.so.3
cp -R valid invalid-rpath
patchelf --set-rpath /tmp/build/lib invalid-rpath/lib/libssl.so.3
"#,
    )?;
    let platform = TargetPlatform::current()?.as_str();
    let mut results = Vec::new();
    for (scenario, expected_success) in [
        ("valid", true),
        ("missing-library", false),
        ("invalid-rpath", false),
    ] {
        let output = recipe_helper("pv_recipe_validate_openssl_prefix")
            .arg(tempdir.path().join(scenario))
            .arg(platform)
            .arg("")
            .output()?;
        assert_eq!(
            output.status.success(),
            expected_success,
            "{scenario}: {output:?}"
        );
        assert!(output.stdout.is_empty());
        results.push((
            scenario,
            expected_success,
            String::from_utf8(output.stderr)?.replace(tempdir.path().as_str(), "<tmp>"),
        ));
    }
    assert_debug_snapshot!(results);
    Ok(())
}

#[test]
fn common_recipe_helper_validates_real_elf_portability() -> Result<()> {
    let tempdir = build_elf_fixture(
        r#"printf '%s\n' 'int fixture(void) { return 0; }' > library.c
printf '%s\n' '#include <stdio.h>' 'int fixture(void);' 'int main(void) { puts("fixture"); return fixture(); }' > main.c
printf '%s\n' 'GLIBC_2.35 { global: fixture; local: *; };' > baseline.map
printf '%s\n' 'GLIBC_2.36 { global: fixture; local: *; };' > newer.map
printf '%s\n' 'GLIBC_ABI_DT_RELR { global: fixture; local: *; };' > newer-abi.map
mkdir -p valid/bin valid/lib
cc -shared -fPIC library.c -Wl,-soname,libfixture.so.1 -Wl,--version-script=baseline.map -o valid/lib/libfixture.so.1
cc main.c -Lvalid/lib -l:libfixture.so.1 '-Wl,-rpath,$ORIGIN/../lib:${ORIGIN}/../lib' -o valid/bin/tool
printf '%s\n' 'ordinary non-ELF content' > valid/README

for scenario in legacy-rpath absolute-rpath missing-library; do
    cp -R valid "$scenario"
done
patchelf --force-rpath --set-rpath '$ORIGIN/../lib' legacy-rpath/bin/tool
patchelf --set-rpath /tmp/build/lib absolute-rpath/bin/tool
rm missing-library/lib/libfixture.so.1

mkdir -p newer-definition/share/nested newer-requirement/bin newer-requirement/lib static/bin
cc -shared -fPIC library.c -Wl,-soname,libfixture.so.1 -Wl,--version-script=newer.map -o newer-definition/share/nested/libfixture.so.1
cc main.c -Lnewer-definition/share/nested -l:libfixture.so.1 '-Wl,-rpath,$ORIGIN/../lib' -o newer-requirement/bin/tool
cc -shared -fPIC library.c -Wl,-soname,libfixture.so.1 -o newer-requirement/lib/libfixture.so.1
mkdir -p abi-link newer-abi/bin newer-abi/lib
cc -shared -fPIC library.c -Wl,-soname,libfixture.so.1 -Wl,--version-script=newer-abi.map -o abi-link/libfixture.so.1
cc main.c -Labi-link -l:libfixture.so.1 '-Wl,-rpath,$ORIGIN/../lib' -o newer-abi/bin/tool
cp newer-requirement/lib/libfixture.so.1 newer-abi/lib/
printf '%s\n' 'int main(void) { return 0; }' > static.c
cc -static static.c -o static/bin/tool
"#,
    )?;

    let [(native_platform, native_arch), (other_platform, other_arch)] = platforms();
    let mut results = Vec::new();
    for (scenario, platform, expected_success) in [
        ("valid", native_platform, true),
        ("legacy-rpath", native_platform, true),
        ("static", native_platform, true),
        ("static", other_platform, false),
        ("absolute-rpath", native_platform, false),
        ("missing-library", native_platform, false),
        ("newer-definition", native_platform, false),
        ("newer-requirement", native_platform, false),
        ("newer-abi", native_platform, false),
    ] {
        let output = recipe_helper("pv_recipe_validate_elf_tree")
            .arg(tempdir.path().join(scenario))
            .arg(platform)
            .output()?;
        assert_eq!(
            output.status.success(),
            expected_success,
            "{scenario} ({platform}): {output:?}"
        );
        assert!(output.stdout.is_empty());
        let error = String::from_utf8(output.stderr)?
            .replace(tempdir.path().as_str(), "<tmp>")
            .replace(native_platform, "<native-platform>")
            .replace(other_platform, "<other-platform>")
            .replace(native_arch, "<native-arch>")
            .replace(other_arch, "<other-arch>");
        results.push((scenario, expected_success, error));
    }
    assert_debug_snapshot!(results);
    Ok(())
}

#[test]
fn postgres_linux_dependency_contract_uses_native_toolchain() -> Result<()> {
    let fixture = RecipeFixture::for_build(&[])?;
    let [(platform, architecture), (other_platform, _)] = platforms();
    let contract = fixture.postgres_dependency_contract(platform)?;
    let wrong_cpu =
        fixture.describe_postgres_dependencies(other_platform, "17", "", "wrong-cpu")?;
    assert!(!wrong_cpu.status.success());
    assert!(
        !fixture
            .tempdir
            .path()
            .join("wrong-cpu/openssl-contract.txt")
            .exists()
    );

    let mut normalized = Vec::new();
    for line in contract.lines() {
        if let Some((key, value)) = line.split_once('=')
            && matches!(key, "compiler_path" | "compiler_version" | "libc_version")
        {
            assert!(!value.is_empty(), "missing native toolchain value: {key}");
            normalized.push(format!("{key}=<{key}>"));
        } else {
            normalized.push(
                line.replace(platform, "<native-platform>")
                    .replace(architecture, "<native-arch>"),
            );
        }
    }
    assert_snapshot!(normalized.join("\n"));
    Ok(())
}

#[test]
fn postgres_linux_smoke_validates_elf_before_initializing_database() -> Result<()> {
    let platform = TargetPlatform::current()?.as_str();
    let mut results = Vec::new();
    for invalid_elf in [false, true] {
        let (initdb, pg_ctl, psql, error) = run_postgres_smoke_fixture(platform, invalid_elf)?;
        assert_eq!(initdb.is_empty(), invalid_elf);
        assert_eq!(pg_ctl.is_empty(), invalid_elf);
        assert_eq!(psql.is_empty(), invalid_elf);
        results.push((
            invalid_elf,
            pg_ctl.matches("action=start").count(),
            pg_ctl.matches("action=stop").count(),
            psql.lines()
                .filter(|line| line.starts_with("CREATE EXTENSION"))
                .count(),
            error,
        ));
    }
    assert_debug_snapshot!(results);
    Ok(())
}

#[test]
fn postgres_linux_build_packages_relocatable_elf_and_rejects_newer_glibc() -> Result<()> {
    let platform = TargetPlatform::current()?.as_str();
    let mut results = Vec::new();
    for build in [PostgresBuild::Valid, PostgresBuild::InvalidElf] {
        let invalid_elf = build == PostgresBuild::InvalidElf;
        let run = run_postgres_build_recipe_smoke(platform, build)?;
        assert_eq!(run.validate_log.is_empty(), invalid_elf);
        assert!(run.fixture.log("CODESIGN")?.is_empty());
        let libraries = run
            .published
            .iter()
            .flat_map(|(archive, _)| archive.regular_files())
            .filter(|entry| entry.contains("/lib/"))
            .map(|entry| entry.replace(platform, "<native-platform>"))
            .collect::<Vec<_>>();
        results.push((
            invalid_elf,
            run.validate_log.replace(platform, "<native-platform>"),
            libraries,
            String::from_utf8(run.output.stderr)?
                .replace(run.fixture.out.as_str(), "<out>")
                .replace(platform, "<native-platform>"),
        ));
    }
    assert_debug_snapshot!(results);
    Ok(())
}

#[test]
fn linux_build_recipes_validate_elf_before_final_outputs() -> Result<()> {
    let mut summaries = Vec::new();
    let platform = TargetPlatform::current()?.as_str();
    for resource in BACKING_RESOURCES {
        for payload in [Payload::Valid, Payload::InvalidElfRpath] {
            let run = build_backing_resource(resource, platform, payload)?;
            let invalid_rpath = payload == Payload::InvalidElfRpath;
            assert!(run.fixture.log("CODESIGN")?.is_empty());
            assert_eq!(run.validate_log.is_empty(), invalid_rpath);
            summaries.push((
                resource,
                invalid_rpath,
                run.validate_log
                    .replace(run.fixture.out.as_str(), "<out>")
                    .replace(platform, "<native-platform>"),
                String::from_utf8(run.output.stderr)?
                    .replace(run.fixture.out.as_str(), "<out>")
                    .replace(platform, "<native-platform>"),
            ));
        }
    }
    assert_debug_snapshot!(summaries);
    Ok(())
}

#[test]
fn php_linux_pair_exports_symbols_for_relocated_modules_and_rejects_newer_glibc() -> Result<()> {
    let platform = TargetPlatform::current()?.as_str();
    let mut results = Vec::new();
    for invalid_elf in [false, true] {
        let invalid = if invalid_elf { "1" } else { "" };
        let run =
            run_php_build_recipe_smoke(platform, None, &[("PV_TEST_PHP_INVALID_ELF", invalid)])?;
        assert_eq!(
            run.output.status.success(),
            !invalid_elf,
            "invalid_elf={invalid_elf}: {:?}",
            run.output
        );
        assert_eq!(run.validate_log.is_empty(), invalid_elf);
        assert!(run.fixture.log("REMOVED_RPATHS")?.is_empty());
        let modules = run
            .artifacts
            .iter()
            .map(|artifact| &artifact.record["php_extensions"])
            .cloned()
            .collect::<Vec<_>>();
        results.push((
            invalid_elf,
            modules,
            run.fixture
                .build_log("SPC")?
                .replace(platform, "<native-platform>"),
            run.validate_log.replace(platform, "<native-platform>"),
            String::from_utf8(run.output.stderr)?
                .replace(run.fixture.out.as_str(), "<out>")
                .replace(platform, "<native-platform>"),
        ));
    }
    assert_debug_snapshot!(results);
    Ok(())
}
