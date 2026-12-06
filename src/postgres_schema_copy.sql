-- Copies the tenant schema {source} into the new schema {target}: sequences, tables, rows,
-- defaults, constraints, indexes, and foreign keys. It runs in one REPEATABLE READ transaction,
-- so the copy sees one snapshot of the source, and a failure leaves no target schema.
--
-- {source} and {target} are safe identifiers ([a-z0-9_-]), checked before they get here.
DO $copy$
DECLARE
  src text := '{source}';
  dst text := '{target}';
  src_oid oid;
  r record;
  unsupported text;
  columns text;
  last bigint;
  called boolean;
  statements text[] := '{}';
  statement text;
BEGIN
  SELECT oid INTO src_oid FROM pg_namespace WHERE nspname = src;
  IF src_oid IS NULL THEN
    RAISE EXCEPTION 'tenancy: the schema % does not exist', src;
  END IF;

  -- Objects that this copy can't reproduce. Refuse them instead of copying a part.
  SELECT string_agg(format('%s %I', kind, name), ', ' ORDER BY kind, name) INTO unsupported FROM (
    SELECT CASE c.relkind WHEN 'v' THEN 'view' WHEN 'm' THEN 'materialized view'
             WHEN 'f' THEN 'foreign table' ELSE 'partitioned table' END AS kind, c.relname AS name
      FROM pg_class c WHERE c.relnamespace = src_oid AND c.relkind IN ('v', 'm', 'f', 'p')
    UNION ALL
    SELECT 'inherited table', c.relname FROM pg_inherits i JOIN pg_class c ON c.oid = i.inhrelid
      WHERE c.relnamespace = src_oid
    UNION ALL
    SELECT 'routine', p.proname FROM pg_proc p WHERE p.pronamespace = src_oid
    UNION ALL
    SELECT 'type', t.typname FROM pg_type t WHERE t.typnamespace = src_oid
      AND (t.typtype IN ('e', 'd', 'r', 'm')
        OR (t.typtype = 'c' AND (SELECT c.relkind FROM pg_class c WHERE c.oid = t.typrelid) = 'c'))
    UNION ALL
    SELECT 'trigger', g.tgname FROM pg_trigger g JOIN pg_class c ON c.oid = g.tgrelid
      WHERE c.relnamespace = src_oid AND NOT g.tgisinternal
    UNION ALL
    SELECT 'rule', w.rulename FROM pg_rewrite w JOIN pg_class c ON c.oid = w.ev_class
      WHERE c.relnamespace = src_oid AND w.rulename <> '_RETURN'
    UNION ALL
    SELECT 'policy', p.polname FROM pg_policy p JOIN pg_class c ON c.oid = p.polrelid
      WHERE c.relnamespace = src_oid
  ) objects;
  IF unsupported IS NOT NULL THEN
    RAISE EXCEPTION 'tenancy: the schema % holds objects that a copy does not support: %', src, unsupported;
  END IF;

  EXECUTE format('CREATE SCHEMA %I', dst);

  -- Sequences, except the ones of identity columns: a table's LIKE makes those.
  FOR r IN
    SELECT c.relname, s.* FROM pg_class c JOIN pg_sequence s ON s.seqrelid = c.oid
    WHERE c.relnamespace = src_oid AND c.relkind = 'S'
      AND NOT EXISTS (SELECT 1 FROM pg_depend d WHERE d.classid = 'pg_class'::regclass
        AND d.objid = c.oid AND d.deptype = 'i')
    ORDER BY c.relname
  LOOP
    EXECUTE format('CREATE SEQUENCE %I.%I AS %s INCREMENT %s MINVALUE %s MAXVALUE %s START %s CACHE %s %s',
      dst, r.relname, format_type(r.seqtypid, NULL), r.seqincrement, r.seqmin, r.seqmax, r.seqstart,
      r.seqcache, CASE WHEN r.seqcycle THEN 'CYCLE' ELSE 'NO CYCLE' END);
    EXECUTE format('SELECT last_value, is_called FROM %I.%I', src, r.relname) INTO last, called;
    PERFORM setval(format('%I.%I', dst, r.relname)::regclass, last, called);
  END LOOP;

  -- Tables with their columns, NOT NULL and CHECK constraints, and identity and generated
  -- columns. Then their rows.
  FOR r IN SELECT c.oid, c.relname, c.relpersistence FROM pg_class c
    WHERE c.relnamespace = src_oid AND c.relkind = 'r' ORDER BY c.relname
  LOOP
    EXECUTE format('CREATE %s TABLE %I.%I (LIKE %I.%I INCLUDING ALL EXCLUDING DEFAULTS EXCLUDING INDEXES)',
      CASE WHEN r.relpersistence = 'u' THEN 'UNLOGGED' ELSE '' END, dst, r.relname, src, r.relname);
    SELECT string_agg(quote_ident(a.attname), ', ' ORDER BY a.attnum) INTO columns FROM pg_attribute a
      WHERE a.attrelid = r.oid AND a.attnum > 0 AND NOT a.attisdropped AND a.attgenerated = '';
    IF columns IS NOT NULL THEN
      EXECUTE format('INSERT INTO %I.%I (%s) OVERRIDING SYSTEM VALUE SELECT %s FROM %I.%I',
        dst, r.relname, columns, columns, src, r.relname);
    END IF;
  END LOOP;

  -- The rest is read as text with only the source on the search path, so it names the source's
  -- objects without their schema. It then runs with only the target on the search path, where
  -- the same names are the target's objects.
  PERFORM set_config('search_path', quote_ident(src), true);

  -- Column defaults, such as `nextval('notes_id_seq'::regclass)`.
  FOR r IN SELECT c.relname, a.attname, pg_get_expr(d.adbin, d.adrelid) AS expression
    FROM pg_attrdef d JOIN pg_class c ON c.oid = d.adrelid
    JOIN pg_attribute a ON a.attrelid = d.adrelid AND a.attnum = d.adnum
    WHERE c.relnamespace = src_oid AND c.relkind = 'r' AND a.attgenerated = ''
  LOOP
    statements := statements || format('ALTER TABLE %I.%I ALTER COLUMN %I SET DEFAULT %s',
      dst, r.relname, r.attname, r.expression);
  END LOOP;

  -- Primary keys, unique and exclusion constraints, with their names.
  FOR r IN SELECT c.relname, k.conname, pg_get_constraintdef(k.oid) AS definition
    FROM pg_constraint k JOIN pg_class c ON c.oid = k.conrelid
    WHERE c.relnamespace = src_oid AND c.relkind = 'r' AND k.contype IN ('p', 'u', 'x')
    ORDER BY c.relname, k.conname
  LOOP
    statements := statements || format('ALTER TABLE %I.%I ADD CONSTRAINT %I %s',
      dst, r.relname, r.conname, r.definition);
  END LOOP;

  -- Other indexes, with their names. `pg_get_indexdef` always names the table's schema.
  FOR r IN SELECT pg_get_indexdef(i.indexrelid) AS definition FROM pg_index i
    JOIN pg_class c ON c.oid = i.indrelid
    WHERE c.relnamespace = src_oid AND c.relkind = 'r'
      AND NOT EXISTS (SELECT 1 FROM pg_constraint k WHERE k.conindid = i.indexrelid
        AND k.conrelid = i.indrelid AND k.contype IN ('p', 'u', 'x'))
    ORDER BY 1
  LOOP
    statements := statements || regexp_replace(r.definition,
      ' ON (ONLY )?' || quote_ident(src) || '\.', ' ON \1' || quote_ident(dst) || '.');
  END LOOP;

  -- Foreign keys, after the rows, so the order of the tables doesn't matter.
  FOR r IN SELECT c.relname, k.conname, pg_get_constraintdef(k.oid) AS definition
    FROM pg_constraint k JOIN pg_class c ON c.oid = k.conrelid
    WHERE c.relnamespace = src_oid AND c.relkind = 'r' AND k.contype = 'f'
    ORDER BY c.relname, k.conname
  LOOP
    statements := statements || format('ALTER TABLE %I.%I ADD CONSTRAINT %I %s',
      dst, r.relname, r.conname, r.definition);
  END LOOP;

  -- Serial columns own their sequences, so dropping the column drops the sequence.
  FOR r IN SELECT s.relname AS sequence, c.relname AS "table", a.attname
    FROM pg_depend d JOIN pg_class s ON s.oid = d.objid
    JOIN pg_class c ON c.oid = d.refobjid
    JOIN pg_attribute a ON a.attrelid = d.refobjid AND a.attnum = d.refobjsubid
    WHERE d.classid = 'pg_class'::regclass AND d.refclassid = 'pg_class'::regclass
      AND d.deptype = 'a' AND s.relkind = 'S' AND s.relnamespace = src_oid
  LOOP
    statements := statements || format('ALTER SEQUENCE %I.%I OWNED BY %I.%I.%I',
      dst, r.sequence, dst, r."table", r.attname);
  END LOOP;

  PERFORM set_config('search_path', quote_ident(dst), true);
  FOREACH statement IN ARRAY statements LOOP
    EXECUTE statement;
  END LOOP;

  -- Identity columns continue where the source's left off.
  FOR r IN SELECT c.relname, a.attname FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid
    WHERE c.relnamespace = src_oid AND c.relkind = 'r' AND a.attidentity <> '' AND NOT a.attisdropped
  LOOP
    EXECUTE format('SELECT last_value, is_called FROM %s',
      pg_get_serial_sequence(format('%I.%I', src, r.relname), r.attname)) INTO last, called;
    PERFORM setval(pg_get_serial_sequence(format('%I.%I', dst, r.relname), r.attname), last, called);
  END LOOP;
END
$copy$
