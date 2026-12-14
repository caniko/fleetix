let
  nonEmpty = value: builtins.isString value && builtins.match ".*[^[:space:]].*" value != null;
  fail = message: throw "fleetix.modelRoles.resolve: ${message}";
in {
  resolve = {
    catalog,
    roles,
    role,
    profile ? null,
    protocols,
    capabilities ? [],
    privacy ? null,
  }: let
    assignment = roles.${role} or (fail "unknown role '${role}'");
    key = assignment.model or null;
    route = catalog.${key} or (fail "role '${role}' references unknown route '${key}'");
    invalid = message: fail "role '${role}', route '${key}': ${message}";

    available = route.capabilities or [];
    supported = route.supportedEfforts or [];
    base = assignment.effort or null;
    effort =
      if profile == null
      then base
      else route.effortProfiles.${profile} or (invalid "missing effort profile '${profile}'");
    supportedEffort = value: nonEmpty value && builtins.elem value supported;
    expectedEffort =
      if supported == []
      then "null"
      else "one of ${builtins.toJSON supported}";
    provides = capability:
      builtins.elem capability available
      || invalid "missing required capability '${capability}'";
  in
    assert nonEmpty role || fail "expected a nonempty role name";
    assert nonEmpty key || fail "roles.${role}.model must name a catalog route";
    assert (route.id or null) == key || invalid "route id must match its catalog key";
    assert nonEmpty (route.model or null) || invalid "expected a nonempty model";
    assert builtins.isList supported || invalid "supportedEfforts must be a list";
    assert (base == null && supported == [])
    || supportedEffort base
    || invalid "roles.${role}.effort must be ${expectedEffort}";
    assert profile == null || supported != [] || invalid "route does not support effort profiles";
    assert profile == null || nonEmpty profile || invalid "expected a nonempty profile name";
    assert profile == null || supportedEffort effort || invalid "profile '${profile}' requires ${expectedEffort}";
    assert builtins.isList protocols || fail "protocols must be a list";
    assert nonEmpty (route.protocol or null)
    && builtins.elem route.protocol protocols
    || invalid "expected a protocol in ${builtins.toJSON protocols}";
    assert builtins.isList available || invalid "capabilities must be a list";
    assert builtins.isList capabilities || fail "requested capabilities must be a list";
    assert builtins.all provides capabilities;
    assert privacy == null || (route.privacy or null) == privacy || invalid "expected privacy ${builtins.toJSON privacy}"; {
      inherit route effort;
    };
}
