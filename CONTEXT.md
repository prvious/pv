# PV

PV manages local development environments for PHP projects.

## Language

**Project**:
A local application directory managed by PV.
_Avoid_: Site, app

**Project hostname**:
The `.test` hostname PV assigns to a **Project**.
_Avoid_: Domain, site URL

**Project config**:
The `pv.yml` or `pv.yaml` file that declares a **Project's** PV-specific requirements.
_Avoid_: Manifest

**Gateway**:
The PV-managed local web entry point that routes **Project hostnames** to **Projects**.
_Avoid_: Main FrankenPHP

**Managed Resource**:
A tool, runtime, or backing service installed and managed by PV.
_Avoid_: Tool, service when referring to the whole category

**Managed Resource artifact**:
A PV-owned packaged installable for a **Managed Resource**.
_Avoid_: Upstream binary, local build recipe

**PHP track defaults**:
PV-owned PHP configuration associated with a PHP version track.
_Avoid_: php.ini support, custom Project ini

**Artifact manifest**:
The PV-owned catalog of available **Managed Resource artifacts**.
_Avoid_: Project config, per-archive manifest

**Resource allocation**:
A Project-specific object created inside a shared **Managed Resource**.
_Avoid_: Logical resource, project resource

## Relationships

- A **Project** is the unit a developer links into PV.
- A served **Project** has one primary **Project hostname**.
- A **Project hostname** belongs to exactly one **Project**.
- A **Project** may have one **Project config**.
- A **Project** may have many **Resource allocations**.
- A **Resource allocation** belongs to one **Project** and one **Managed Resource**.
- A **Managed Resource** is installed from one or more **Managed Resource artifacts**.
- **PHP track defaults** belong to a PHP version track and apply consistently to PHP execution for that track.
- An **Artifact manifest** lists **Managed Resource artifacts**.
- The **Gateway** routes **Project hostnames** to **Projects**.
