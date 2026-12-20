use anyhow::Result;
use config::ProjectConfig;

#[test]
fn approval_and_execution_share_host_order_and_writes_preserve_other_hosts() -> Result<()> {
    let config = ProjectConfig::parse(
        r#"
hooks:
  prepare:
    - composer install
    - os: [macos, linux]
      run: ./prepare.sh
    - os: windows
      run: |
        $env:APP_ENV = 'testing'
        php artisan migrate
  setup:
    - os: [windows, linux, macos]
      run: done
"#,
    )?;
    let expected = if cfg!(windows) {
        "$env:APP_ENV = 'testing'\nphp artisan migrate\n"
    } else {
        "./prepare.sh"
    };
    assert_eq!(
        config
            .hooks
            .commands()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["composer install", expected, "done"]
    );
    assert_eq!(ProjectConfig::parse(&config.to_yaml()?)?, config);

    let other = if cfg!(windows) { "linux" } else { "windows" };
    let skipped = ProjectConfig::parse(&format!("hooks:\n  setup: [{{os: {other}, run: echo}}]"))?;
    assert!(skipped.hooks.is_empty());
    assert_eq!(ProjectConfig::parse(&skipped.to_yaml()?)?, skipped);
    Ok(())
}

#[test]
fn invalid_steps_are_rejected_before_host_selection() {
    for step in [
        "{os: [], run: echo}",
        "{os: [linux, unix], run: echo}",
        "{os: linux, run: '  '}",
        "{os: windows, shell: pwsh, run: echo}",
        "{os: macos}",
        "{run: echo}",
        "{os: [1], run: echo}",
    ] {
        let yaml = format!("hooks:\n  setup:\n    - {step}");
        assert!(ProjectConfig::parse(&yaml).is_err(), "{step}");
    }
}
