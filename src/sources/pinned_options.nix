{
  locked,
  directory,
  attrPath,
  system,
}:
let
  source = (builtins.fetchTree locked).outPath + directory;
  lib = import (source + "/lib");
  inherit
    (import (source + "/nixos/lib/eval-config.nix") {
      inherit system;
      modules = [ ];
    })
    options
    ;

  isInternal = name: name == "_module" || name == "_freeformOptions";
  childNames =
    set:
    builtins.filter (name: !isInternal name && builtins.isAttrs set.${name}) (builtins.attrNames set);
  subOptions = option: option.type.getSubOptions [ ];

  entryNameDepth =
    type:
    let
      kind = type.name or "";
      nested = type.nestedTypes or { };
    in
    if
      builtins.elem kind [
        "attrsOf"
        "lazyAttrsOf"
        "listOf"
      ]
    then
      1 + entryNameDepth (nested.elemType or { })
    else if kind == "nullOr" then
      entryNameDepth (nested.elemType or { })
    else if kind == "coercedTo" then
      entryNameDepth (nested.finalType or { })
    else
      0;

  descend =
    node: path:
    if path == [ ] then
      node
    else if lib.isOption node then
      if childNames (subOptions node) == [ ] then
        null
      else
        descend (subOptions node) (lib.drop (entryNameDepth node.type) path)
    else if builtins.isAttrs (node.${builtins.head path} or null) then
      descend node.${builtins.head path} (builtins.tail path)
    else
      null;

  text =
    value:
    let
      shown = if builtins.isAttrs value then value.text or null else value;
      forced = builtins.tryEval (builtins.deepSeq shown shown);
    in
    if forced.success && builtins.isString forced.value then forced.value else null;
  render =
    option: fields:
    let
      present = builtins.filter (field: option ? ${field}) fields;
    in
    if present == [ ] then
      null
    else
      text (lib.options.renderOptionValue option.${builtins.head present});
  typeOf = option: option.type.description or "unspecified";
  children =
    set:
    map (name: {
      inherit name;
      type = if lib.isOption set.${name} then typeOf set.${name} else null;
    }) (childNames set);

  node = descend options attrPath;
in
if node == null then
  null
else if lib.isOption node then
  {
    isOption = true;
    type = typeOf node;
    description = text (node.description or null);
    default = render node [
      "defaultText"
      "default"
    ];
    example = render node [ "example" ];
    readOnly = node.readOnly or false;
    declarations = map (file: lib.removePrefix (source + "/") (toString file)) (
      node.declarations or [ ]
    );
    children = children (subOptions node);
  }
else
  {
    isOption = false;
    children = children node;
  }
