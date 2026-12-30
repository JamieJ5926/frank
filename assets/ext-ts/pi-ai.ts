type Schema = Record<string, unknown>;

const OPTIONAL = Symbol("optional");

function optional<T extends Schema>(schema: T): T {
	return Object.defineProperty({ ...schema }, OPTIONAL, { value: true }) as T;
}

function isOptional(schema: Schema): boolean {
	return (schema as Record<symbol, unknown>)[OPTIONAL] === true;
}

function object(properties: Record<string, Schema>, options: Schema = {}): Schema {
	const required = Object.keys(properties).filter((key) => !isOptional(properties[key]));
	return {
		type: "object",
		properties,
		...(required.length > 0 ? { required } : {}),
		additionalProperties: false,
		...options,
	};
}

const builders = {
	object,
	string: (options: Schema = {}): Schema => ({ type: "string", ...options }),
	number: (options: Schema = {}): Schema => ({ type: "number", ...options }),
	boolean: (options: Schema = {}): Schema => ({ type: "boolean", ...options }),
	array: (items: Schema, options: Schema = {}): Schema => ({ type: "array", items, ...options }),
	optional,
	literal: (value: string | number | boolean): Schema => ({ const: value, type: typeof value }),
	union: (schemas: Schema[], options: Schema = {}): Schema => ({ anyOf: schemas, ...options }),
};

export const Type = {
	...builders,
	Object: builders.object,
	String: builders.string,
	Number: builders.number,
	Boolean: builders.boolean,
	Array: builders.array,
	Optional: builders.optional,
	Literal: builders.literal,
	Union: builders.union,
};

export function StringEnum(values: string[]): Schema {
	return { type: "string", enum: values };
}

export function uuidv7(): string {
	return crypto.randomUUID();
}
