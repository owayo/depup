use depup::{
    domain::{Language, ManifestUpdateResult, UpdateResult},
    manifest::{ManifestWriter, detect_manifests, parser_for},
};
use std::fs;

#[test]
fn central_and_project_references_are_updated_at_their_declarations() {
    let dir = tempfile::tempdir().unwrap();
    let props = dir.path().join("Directory.Packages.props");
    let project = dir.path().join("App.csproj");
    let central = "\u{feff}<Project>\r\n<ItemGroup><PackageVersion Include=\"Shared\" Version=\"1.0.0\" /></ItemGroup>\r\n</Project>";
    let app = r#"<Project Sdk="Microsoft.NET.Sdk"><ItemGroup>
        <PackageReference Include="Shared" />
        <PackageReference Include="Direct" Version="1.0.0" />
    </ItemGroup></Project>"#;
    fs::write(&props, central).unwrap();
    fs::write(&project, app).unwrap();
    let manifests = detect_manifests(dir.path());
    assert_eq!(manifests.len(), 2);
    for m in manifests {
        assert_eq!(m.language, Language::NuGet);
        let parser = parser_for(&m.path, m.language);
        let text = fs::read_to_string(&m.path).unwrap();
        let deps = parser.parse(text.trim_start_matches('\u{feff}')).unwrap();
        assert_eq!(deps.len(), 1);
        assert_eq!(
            deps[0].name,
            if m.path == props { "Shared" } else { "Direct" }
        );
        let mut plan = ManifestUpdateResult::new(&m.path, m.language);
        plan.add_result(UpdateResult::update(deps[0].clone(), "1.2.3"));
        for dry in [true, false] {
            let result = ManifestWriter::new(dry)
                .apply_updates(&plan, parser.as_ref())
                .unwrap();
            assert_eq!(result.updates_applied, 1);
            assert_eq!(result.file_modified, !dry);
            assert_eq!(
                fs::read_to_string(&m.path).unwrap(),
                if dry {
                    text.clone()
                } else {
                    text.replace("1.0.0", "1.2.3")
                }
            );
        }
    }
}

#[test]
fn detects_project_types_even_when_sources_need_verification() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("project");
    fs::create_dir(&project).unwrap();
    for name in [
        "Lib.fsproj",
        "Lib.vbproj",
        "Lib.vcxproj",
        "packages.config",
        "NuGet.sln",
        "packages.lock.json",
    ] {
        fs::write(project.join(name), "").unwrap();
    }
    assert_eq!(detect_manifests(&project).len(), 4);
    fs::write(dir.path().join("NuGet.Config"), "<configuration/>").unwrap();
    assert_eq!(detect_manifests(&project).len(), 4);
}
