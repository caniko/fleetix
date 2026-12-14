{modelRoles}: let
  basic = {
    id = "text";
    model = "example-v1";
    protocol = "chat";
  };
  route =
    basic
    // {
      supportedEfforts = ["low" "high"];
      effortProfiles.deep = "high";
      capabilities = ["tools" "images"];
      privacy = "local";
    };
  assignment = {
    model = "text";
    effort = "low";
  };
  resolve = overrides:
    modelRoles.resolve ({
        catalog.text = route;
        roles.writer = assignment;
        role = "writer";
        protocols = ["messages" "chat"];
      }
      // overrides);
  rejects = overrides: !(builtins.tryEval (builtins.deepSeq (resolve overrides) true)).success;
  plain = {
    catalog.text = basic;
    roles.writer.model = "text";
  };
in
  assert resolve {}
  == {
    inherit route;
    effort = "low";
  };
  assert resolve {
    profile = "deep";
    capabilities = ["images" "tools"];
    privacy = "local";
  }
  == {
    inherit route;
    effort = "high";
  };
  assert resolve plain
  == {
    route = basic;
    effort = null;
  };
  assert (resolve {
    catalog.text = basic // {supportedEfforts = [];};
    roles.writer = assignment // {effort = null;};
  }).effort
  == null;
  assert rejects {role = "missing";};
  assert rejects {roles.writer = {};};
  assert rejects {roles.writer.model = "missing";};
  assert rejects {catalog.text = route // {id = "other";};};
  assert rejects {catalog.text = removeAttrs route ["id"];};
  assert rejects {catalog.text = removeAttrs route ["model"];};
  assert rejects {catalog.text = route // {model = "";};};
  assert rejects {protocols = ["messages"];};
  assert rejects {protocols = [];};
  assert rejects {catalog.text = removeAttrs route ["protocol"];};
  assert rejects {capabilities = ["tools" "audio"];};
  assert rejects (plain // {capabilities = ["tools"];});
  assert rejects {privacy = "remote";};
  assert rejects (plain // {privacy = "local";});
  assert rejects {roles.writer.model = "text";};
  assert rejects {roles.writer = assignment // {effort = null;};};
  assert rejects {catalog.text = basic;};
  assert rejects {
    roles.writer = assignment // {effort = "medium";};
    profile = "deep";
  };
  assert rejects {profile = "missing";};
  assert rejects {
    profile = "deep";
    catalog.text = removeAttrs route ["effortProfiles"];
  };
  assert rejects {
    profile = "deep";
    catalog.text = route // {effortProfiles.deep = null;};
  };
  assert rejects (plain // {profile = "deep";});
  assert rejects {
    profile = "deep";
    catalog.text = route // {effortProfiles.deep = "medium";};
  };
  assert rejects (plain
    // {
      profile = "deep";
      catalog.text = basic // {effortProfiles.deep = null;};
    }); true
