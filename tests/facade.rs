//! The package keeps to edom's package API (spec/packages/api.md R6 to R9, R34, R49, R50),
//! its manifest names the packages its crate depends on (spec/packages/dist.md R3), and
//! no crate of the core names anything of it (spec/packages/model.md R61): edom's checks
//! (`edom_test_support`), run against the edom checkout this repository builds with
//! (edom decision 0182).

#[test]
fn the_crate_keeps_to_the_package_api() {
    edom_test_support::facade::check_crate(&edom_test_support::manifest_dir!());
}

#[test]
fn the_manifest_names_the_packages_its_crate_depends_on() {
    let manifest = (edom_envrc::package().manifest)();
    edom_test_support::facade::check_depends(
        &edom_test_support::manifest_dir!(),
        &manifest.depends,
    );
}

#[test]
fn no_crate_of_the_core_names_the_package() {
    let mut ed = edom_dist::editor_with(crate::packages());
    let src = edom_test_support::manifest_dir!().join("src");
    let found = edom_test_support::boundary::check(
        &edom_test_support::edom_root(),
        &mut ed,
        &[("envrc", src)],
    );
    assert!(found.names > 0, "no names of the package found");
    assert!(
        found.places.is_empty(),
        "crates of the core name the package:\n{}",
        found.places.join("\n")
    );
}
