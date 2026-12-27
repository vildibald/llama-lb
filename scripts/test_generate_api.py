import copy
import unittest

try:
    from scripts import generate_api
except ImportError:
    import generate_api

JSON = "application/json"


def operation(name, tag="Admin", **fields):
    return {"operationId": name, "tags": [tag], "responses": {}, **fields}


def parameter(name, place, kind="string", **fields):
    return {"name": name, "in": place, "schema": {"type": kind}, **fields}


def answering(schema, code="200", **fields):
    return {code: {"content": {JSON: {"schema": schema}}, **fields}}


def typed(schema, code="200", schemas=None, **fields):
    paths = {"/a": {"get": {**operation("getA"), "responses": answering(schema, code, **fields)}}}
    return generate(paths, schemas)


def record(properties, required=()):
    return {"type": "object", "required": list(required), "properties": properties}


def generate(paths, schemas=None):
    spec = {"paths": copy.deepcopy(paths), "components": {"schemas": schemas or {}}}
    return generate_api.Generator(spec).generate()


class GenerateTest(unittest.TestCase):
    def test_methods_of_a_path_share_a_route(self):
        code = generate({"/a": {"get": operation("getA"), "post": operation("createA")}})
        self.assertIn('.route("/a", routing::get(T::get_a).post(T::create_a))', code)

    def test_public_operations_have_their_own_trait(self):
        code = generate({"/a": {"get": operation("open", security=[]), "post": operation("shut")}})
        self.assertIn('.route("/a", routing::get(T::open))', code)
        self.assertIn('.route("/a", routing::post(T::shut))', code)
        self.assertIn("pub trait AdminPublic:", code)
        self.assertIn("pub fn admin_public_routes<T: AdminPublic>()", code)

    def test_path_parameters_keep_the_order_of_the_path(self):
        parameters = [parameter("b", "path", "integer"), parameter("a", "path")]
        code = generate({"/{a}/{b}": {"get": operation("x", parameters=parameters)}})
        self.assertIn("path: Path<(String, i64)>", code)

    def test_query_parameters_are_optional_unless_required(self):
        parameters = [
            parameter("section", "query", required=True),
            parameter("type", "query"),
            {"name": "limit", "in": "query", "schema": {"type": "integer", "minimum": 1, "maximum": 9}},
        ]
        code = generate({"/a": {"get": operation("listA", parameters=parameters)}})
        self.assertIn("query: Query<ListAQuery>", code)
        self.assertIn("pub section: String,", code)
        self.assertIn("pub r#type: Option<String>,", code)
        self.assertIn("pub limit: Option<u32>,", code)

    def test_bodies_are_typed_or_raw(self):
        schema = {
            "type": "object",
            "required": ["id"],
            "properties": {"id": {"type": "string"}, "tags": {"type": "array", "items": {"type": "string"}}},
        }
        body = {"requestBody": {"content": {JSON: {"schema": schema}}}}
        code = generate({"/a": {"post": operation("createA", **body)}})
        self.assertIn("body: Json<CreateABody>", code)
        self.assertIn("pub id: String,", code)
        self.assertIn("pub tags: Option<Vec<String>>,", code)
        code = generate({"/a": {"post": operation("createA", tag="Client", **body)}})
        self.assertIn("body: Body)", code)
        self.assertNotIn("CreateABody", code)

    def test_mapped_schemas_use_the_type_written_by_hand(self):
        schema = {"$ref": "#/components/schemas/BackendCreate"}
        body = {"requestBody": {"content": {JSON: {"schema": schema}}}}
        code = generate({"/a": {"post": operation("createA", **body)}}, {"BackendCreate": {"type": "object"}})
        self.assertIn("body: Json<crate::db::Patch>", code)

    def test_answers_are_typed(self):
        fields = {
            "id": {"type": "integer"},
            "name": {"type": ["string", "null"]},
            "hint": {"type": "string"},
        }
        code = typed(record(fields, ["id", "name"]))
        self.assertIn("Output = Result<Json<GetAResponse>, Self::Error>>", code)
        self.assertIn("type Error: IntoResponse + Send;", code)
        self.assertIn("#[derive(Serialize)]\npub struct GetAResponse", code)
        self.assertIn("pub id: i64,", code)
        self.assertIn("    pub name: Option<String>,", code)
        skip = '    #[serde(skip_serializing_if = "Option::is_none")]\n    pub hint: Option<String>,'
        self.assertIn(skip, code)
        self.assertIn("Result<Created<GetAResponse>,", typed(record(fields, ["name"]), "201"))
        with_headers = typed(record(fields, ["name"]), headers={"Set-Cookie": {}})
        self.assertIn("Result<(HeaderMap, Json<GetAResponse>),", with_headers)

    def test_answers_without_a_type(self):
        for responses in [{"204": {}}, {"303": {}}, {"200": {"content": {"text/plain": {}}}}]:
            code = generate({"/a": {"get": {**operation("getA"), "responses": responses}}})
            self.assertIn("impl Future<Output = Response>", code)
            self.assertNotIn("type Error", code)

    def test_composed_schemas(self):
        text = {"type": "string"}
        schemas = {"One": record({"a": text}, ["a"]), "Two": record({"b": text}, ["b"])}
        refs = [{"$ref": "#/components/schemas/One"}, {"$ref": "#/components/schemas/Two"}]
        code = typed({"oneOf": refs}, schemas=schemas)
        self.assertIn("#[serde(untagged)]\npub enum GetAResponse {\n    One(One),", code)
        code = typed({"allOf": refs}, schemas=schemas)
        self.assertIn("pub struct GetAResponse {\n    pub a: String,\n    pub b: String,", code)
        nullable = record({"one": {"anyOf": [refs[0], {"type": "null"}]}}, ["one"])
        self.assertIn("pub one: Option<One>,", typed(nullable, schemas=schemas))

    def test_vague_answers_are_refused(self):
        text = {"type": ["string", "null"]}
        for schema in [
            {"type": "object"},
            {"type": "object", "properties": {"a": text}},
            record({"a": text}),
        ]:
            with self.subTest(schema=schema), self.assertRaises(generate_api.SpecError):
                typed(schema)

    def test_problems_are_reported(self):
        untyped = {"requestBody": {"content": {JSON: {"schema": {"type": "object"}}}}}
        for paths in [
            {"/a": {"get": {"tags": ["Admin"]}}},
            {"/a": {"get": operation("same")}, "/b": {"get": operation("same")}},
            {"/{a}": {"get": operation("x")}},
            {"/a": {"head": operation("x")}},
            {"/a": {"post": operation("x", **untyped)}},
        ]:
            with self.subTest(paths=paths), self.assertRaises(generate_api.SpecError):
                generate(paths)


if __name__ == "__main__":
    unittest.main()
