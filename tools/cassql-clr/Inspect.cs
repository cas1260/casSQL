using System.Collections.Immutable;
using System.Reflection;
using System.Reflection.Metadata;
using System.Reflection.PortableExecutable;

static class Inspection
{
    public static void Write(byte[] image, BinaryWriter writer)
    {
        using var pe = new PEReader(new MemoryStream(image, writable: false));
        if (!pe.HasMetadata || pe.PEHeaders.CorHeader is not { } header || (header.Flags & CorFlags.ILOnly) == 0)
            throw new BadImageFormatException("O CLR aceita somente assemblies IL gerenciados.");
        var md = pe.GetMetadataReader();
        var assembly = md.GetAssemblyDefinition();
        if (md.MethodDefinitions.Any(h => (md.GetMethodDefinition(h).Attributes & MethodAttributes.PinvokeImpl) != 0))
            throw new BadImageFormatException("DllImport não é suportado em assemblies CLR.");
        Identity(writer, md, assembly.Name, assembly.Version, assembly.Culture, assembly.PublicKey, (uint)assembly.Flags);
        writer.Write(md.GetGuid(md.GetModuleDefinition().Mvid).ToByteArray());
        Wire.String(writer, pe.PEHeaders.CoffHeader.Machine switch
        {
            Machine.I386 when (header.Flags & CorFlags.Requires32Bit) == 0 => "msil",
            Machine.I386 => "x86", Machine.Amd64 => "amd64", Machine.Arm64 => "arm64",
            Machine.Arm or Machine.ArmThumb2 => "arm", Machine.IA64 => "ia64", _ => "none"
        });
        writer.Write(md.AssemblyReferences.Count);
        foreach (var handle in md.AssemblyReferences)
        {
            var reference = md.GetAssemblyReference(handle);
            Identity(writer, md, reference.Name, reference.Version, reference.Culture, reference.PublicKeyOrToken, (uint)reference.Flags);
        }

        writer.Write(md.TypeDefinitions.Count);
        foreach (var handle in md.TypeDefinitions)
        {
            var type = md.GetTypeDefinition(handle);
            Wire.String(writer, Names.Instance.GetTypeFromDefinition(md, handle, 0));
            writer.Write((uint)type.Attributes);
            var aggregate = Attribute(md, type.GetCustomAttributes(), "Microsoft.SqlServer.Server.SqlUserDefinedAggregateAttribute");
            writer.Write(aggregate != null);
            writer.Write(type.GetMethods().Count);
            foreach (var methodHandle in type.GetMethods())
            {
                var method = md.GetMethodDefinition(methodHandle);
                Wire.String(writer, md.GetString(method.Name));
                writer.Write((uint)method.Attributes);
                writer.Write(method.GetGenericParameters().Count != 0 || type.GetGenericParameters().Count != 0);
                var signature = method.DecodeSignature(Names.Instance, null);
                Wire.String(writer, signature.ReturnType);
                var parameters = method.GetParameters().Select(md.GetParameter).ToDictionary(p => (int)p.SequenceNumber);
                writer.Write(signature.ParameterTypes.Length);
                for (int i = 0; i < signature.ParameterTypes.Length; i++)
                {
                    parameters.TryGetValue(i + 1, out var p);
                    Wire.String(writer, p.Name.IsNil ? "" : md.GetString(p.Name));
                    Wire.String(writer, signature.ParameterTypes[i]);
                    writer.Write((uint)p.Attributes);
                }
                var function = Attribute(md, method.GetCustomAttributes(), "Microsoft.SqlServer.Server.SqlFunctionAttribute");
                var named = function?.DecodeValue(Names.Instance).NamedArguments ?? [];
                writer.Write(named.Any(p => p.Name == "DataAccess" && p.Value is 1));
                writer.Write(named.Any(p => p.Name == "SystemDataAccess" && p.Value is 1));
                Wire.String(writer, named.FirstOrDefault(p => p.Name == "FillRowMethodName").Value as string ?? "");
            }
        }
    }

    private static void Identity(BinaryWriter writer, MetadataReader md, StringHandle name, Version version, StringHandle culture, BlobHandle key, uint flags)
    {
        var simpleName = md.GetString(name);
        Wire.String(writer, simpleName);
        foreach (var part in new[] { version.Major, version.Minor, version.Build, version.Revision }) writer.Write((ushort)part);
        Wire.String(writer, md.GetString(culture));
        var keyBytes = md.GetBlobBytes(key);
        Wire.Blob(writer, keyBytes);
        writer.Write(flags);
        var identity = new AssemblyName { Name = simpleName };
        if ((flags & (uint)AssemblyFlags.PublicKey) != 0) identity.SetPublicKey(keyBytes);
        else identity.SetPublicKeyToken(keyBytes);
        Wire.Blob(writer, identity.GetPublicKeyToken() ?? []);
        writer.Write(UserAssemblies.IsFramework(simpleName));
    }

    private static CustomAttribute? Attribute(MetadataReader md, CustomAttributeHandleCollection attributes, string name)
    {
        foreach (var handle in attributes)
        {
            var attribute = md.GetCustomAttribute(handle);
            var parent = attribute.Constructor.Kind switch
            {
                HandleKind.MemberReference => md.GetMemberReference((MemberReferenceHandle)attribute.Constructor).Parent,
                HandleKind.MethodDefinition => md.GetMethodDefinition((MethodDefinitionHandle)attribute.Constructor).GetDeclaringType(),
                _ => default(EntityHandle)
            };
            if (parent.Kind == HandleKind.TypeReference && Names.Instance.GetTypeFromReference(md, (TypeReferenceHandle)parent, 0) == name)
            {
                var scope = md.GetTypeReference((TypeReferenceHandle)parent).ResolutionScope;
                if (scope.Kind == HandleKind.AssemblyReference && md.GetString(md.GetAssemblyReference((AssemblyReferenceHandle)scope).Name) == "System.Data")
                    return attribute;
            }
        }
        return null;
    }

    private sealed class Names : ISignatureTypeProvider<string, object?>, ICustomAttributeTypeProvider<string>
    {
        public static readonly Names Instance = new();
        private static string Name(MetadataReader md, StringHandle ns, StringHandle type) => ns.IsNil ? md.GetString(type) : md.GetString(ns) + "." + md.GetString(type);
        public string GetTypeFromDefinition(MetadataReader md, TypeDefinitionHandle handle, byte rawTypeKind)
        {
            var names = new List<string>();
            for (var current = handle; !current.IsNil;)
            {
                if (names.Count == 64) throw new BadImageFormatException("Aninhamento de tipos inválido.");
                var type = md.GetTypeDefinition(current);
                names.Add(Name(md, type.Namespace, type.Name));
                current = type.GetDeclaringType();
            }
            names.Reverse();
            return string.Join('+', names);
        }
        public string GetTypeFromReference(MetadataReader md, TypeReferenceHandle handle, byte rawTypeKind)
        {
            var names = new List<string>();
            for (var current = handle; !current.IsNil;)
            {
                if (names.Count == 64) throw new BadImageFormatException("Aninhamento de tipos referenciados inválido.");
                var type = md.GetTypeReference(current);
                names.Add(Name(md, type.Namespace, type.Name));
                current = type.ResolutionScope.Kind == HandleKind.TypeReference ? (TypeReferenceHandle)type.ResolutionScope : default;
            }
            names.Reverse();
            return string.Join('+', names);
        }
        public string GetPrimitiveType(PrimitiveTypeCode typeCode) => "System." + typeCode;
        public string GetSZArrayType(string elementType) => elementType + "[]";
        public string GetArrayType(string elementType, ArrayShape shape) => elementType + "[rank=" + shape.Rank + "]";
        public string GetByReferenceType(string elementType) => elementType + "&";
        public string GetPointerType(string elementType) => elementType + "*";
        public string GetGenericInstantiation(string genericType, ImmutableArray<string> typeArguments) => genericType + "[" + string.Join(',', typeArguments) + "]";
        public string GetGenericMethodParameter(object? context, int index) => "!!" + index;
        public string GetGenericTypeParameter(object? context, int index) => "!" + index;
        public string GetModifiedType(string modifier, string unmodifiedType, bool isRequired) => unmodifiedType;
        public string GetPinnedType(string elementType) => elementType;
        public string GetFunctionPointerType(MethodSignature<string> signature) => "fnptr";
        public string GetTypeFromSpecification(MetadataReader md, object? context, TypeSpecificationHandle handle, byte rawTypeKind) => "<typespec>";
        public string GetSystemType() => "System.Type";
        public bool IsSystemType(string type) => type == "System.Type";
        public PrimitiveTypeCode GetUnderlyingEnumType(string type) => PrimitiveTypeCode.Int32;
        public string GetTypeFromSerializedName(string name) => name.Split(',', 2)[0];
    }
}
