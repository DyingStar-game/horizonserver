#!/usr/bin/env python3
"""Fill the persistence database (ScyllaDB) with hauling boxes, to test Horizon on a huge world.

Spreads `--per-body` boxes over every planet and moon of the database and `--space` boxes
between them, written straight to `<keyspace>.items` in the format of the persistence service
(services/persistence/src/db/queries.rs). Local clusters only.

Uuids and positions only depend on the body and the box number: a second run rewrites the same
rows, so it resumes an interrupted one, and a larger `--per-body` keeps the boxes already there.

Boxes lie on the reference sphere of their body, not on its relief.

`--patch <name or uuid of a village>` writes instead `--patch-boxes` boxes within `--patch-radius` metres of
that village, at its altitude: somewhere dense to cross, on foot or at 300 km/h. `--unpatch` with the same
numbers deletes them.

Needs the `cassandra` driver, which the ScyllaDB image bundles. Run it in a pod of its own, never
in the ScyllaDB pod, whose memory limit it would share:

    K="kubectl --context k3d-dyingstar -n dyingstar"
    $K create configmap seed-hauling --from-file=scripts/seed_hauling_boxes.py
    $K run seed-hauling --restart=Never --image=docker.io/scylladb/scylla:6.2 --overrides='{"spec":
      {"volumes":[{"name":"s","configMap":{"name":"seed-hauling"}}],"containers":[{"name":"seed-hauling",
      "image":"docker.io/scylladb/scylla:6.2","volumeMounts":[{"name":"s","mountPath":"/seed"}],
      "command":["/opt/scylladb/python3/bin/python3","-u","/seed/seed_hauling_boxes.py","--per-body","500000"]}]}}'
    $K logs -f seed-hauling
    $K delete pod/seed-hauling configmap/seed-hauling

`--verify` writes nothing: it reads the whole table and counts the boxes of each body.
"""

import argparse
import json
import math
import multiprocessing
import random
import shutil
import sys
import time
import uuid
from collections import Counter

OBJECT_TYPE = "crate_container"
SCENE = "scenes/_universe/props/containers/hauling_box.tscn"
WEIGHT = 50.0

# Never change it: the uuid of every box is drawn from it.
UUID_NAMESPACE = uuid.UUID("5b0c5d3e-7a53-4f0e-9a0b-6d1f6c0c9e11")

# Scene of a body -> its `map_radius_km` (DyingStar/scenes/systems/tarsis/*.tscn).
RADIUS_KM = {
    "tarsis_1": 4678.7,
    "tarsis_2": 3122.7,
    "tarsis_3": 6356.0,
    "tarsis_3_1": 1500.0,
    "tarsis_3_2": 700.0,
    "tarsis_4": 5875.0,
    "tarsis_4_1": 1146.0,
    "tarsis_5": 69291.7,
    "tarsis_5_1": 2552.0,
    "tarsis_5_2": 5900.0,
    "tarsis_5_3": 3632.0,
    "tarsis_5_4": 7757.0,
    "tarsis_5_5": 809.0,
    "tarsis_5_6": 10023.0,
    "tarsis_6": 26806.5,
    "tarsis_6_1": 5775.0,
    "tarsis_6_2": 3568.0,
    "tarsis_7": 3515.1,
    "tarsis_8": 3467.5,
}

SPACE = "space"
# Edge of a cell (m): the persistence service files every object by place (src/db/places.rs), and Horizon
# reads them by these places. A row without its own is never read.
CELL = 2048.0
# Distance to the star of the boxes in space (m).
SPACE_MIN_M, SPACE_MAX_M = 1e10, 2e12

# Boxes drawn from one random seed, and the unit of work of a writer. Changing it moves every box.
CHUNK = 10_000
MAX_ATTEMPTS = 12


def random_direction(rng):
    """Unit vector, uniform over the sphere."""
    z = rng.uniform(-1.0, 1.0)
    angle = rng.uniform(0.0, 2.0 * math.pi)
    r = math.sqrt(max(0.0, 1.0 - z * z))
    return (r * math.cos(angle), r * math.sin(angle), z)


def cross(a, b):
    return (a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0])


def surface_euler(up, yaw):
    """Euler angles (Godot order, YXZ) of a box standing along `up`: PropSpawn.surface_euler."""
    ref = (0.0, 0.0, -1.0) if abs(up[2]) < 0.9 else (1.0, 0.0, 0.0)
    x = cross(ref, up)
    length = math.sqrt(x[0] ** 2 + x[1] ** 2 + x[2] ** 2)
    x = (x[0] / length, x[1] / length, x[2] / length)
    side = cross(up, x)
    c, s = math.cos(yaw), math.sin(yaw)
    x = (x[0] * c + side[0] * s, x[1] * c + side[1] * s, x[2] * c + side[2] * s)
    z = cross(x, up)
    # The columns of the basis are x, up, z.
    return (
        math.asin(max(-1.0, min(1.0, -z[1]))),
        math.atan2(z[0], z[2]),
        math.atan2(x[1], up[1]),
    )


def vec3(x, y, z, digits):
    return json.dumps({"x": round(x, digits), "y": round(y, digits), "z": round(z, digits)}, separators=(",", ":"))


def place_of(parent_id, position):
    return ":".join([parent_id or SPACE, *(str(math.floor(v / CELL)) for v in position)])


def box_row(name, parent_id, position, up, yaw):
    """One row of `items`, in the order of COLUMNS."""
    box = str(uuid.uuid5(UUID_NAMESPACE, name))
    data = f'[{{"type":"{OBJECT_TYPE}","uuid":"{box}","weight":{WEIGHT}}}]'
    # Of the position as written: a rounded one may be in the next cell.
    position = [round(v, 3) for v in position]
    return (box, OBJECT_TYPE, data, parent_id, SCENE, vec3(*position, 3), vec3(*surface_euler(up, yaw), 4),
            place_of(parent_id, position))


def boxes(key, parent_id, radius_m, first, last):
    """Rows `first` to `last` (excluded) of a body; they must belong to one chunk."""
    rng = random.Random(f"{key}:{first // CHUNK}")
    rows = []
    for number in range(first - first % CHUNK, last):
        up = random_direction(rng)
        yaw = rng.uniform(-math.pi, math.pi)
        if key == SPACE:
            distance = math.exp(rng.uniform(math.log(SPACE_MIN_M), math.log(SPACE_MAX_M)))
        else:
            distance = radius_m
        if number < first:
            continue
        rows.append(box_row(f"{key}:{number}", parent_id, [v * distance for v in up], up, yaw))
    return rows


def patch_boxes(village, parent_id, centre, radius_m, count):
    """Rows of `count` boxes spread evenly over the ground within `radius_m` of `centre`, at its altitude."""
    altitude = math.sqrt(sum(v * v for v in centre))
    up = tuple(v / altitude for v in centre)
    ref = (0.0, 0.0, -1.0) if abs(up[2]) < 0.9 else (1.0, 0.0, 0.0)
    x = cross(ref, up)
    length = math.sqrt(sum(v * v for v in x))
    x = tuple(v / length for v in x)
    z = cross(x, up)
    rng = random.Random(f"patch:{village}")
    rows = []
    for number in range(count):
        # The square root: as many boxes per km2 at the edge as in the middle.
        distance, angle = radius_m * math.sqrt(rng.random()), rng.uniform(0.0, 2.0 * math.pi)
        a, b = distance * math.cos(angle), distance * math.sin(angle)
        flat = [c + a * i + b * j for c, i, j in zip(centre, x, z)]
        length = math.sqrt(sum(v * v for v in flat))
        here = tuple(v / length for v in flat)
        rows.append(box_row(f"patch:{village}:{number}", parent_id, [v * altitude for v in here], here,
                            rng.uniform(-math.pi, math.pi)))
    return rows


def connect(args):
    from cassandra.cluster import Cluster

    cluster = Cluster([args.host], connect_timeout=30, control_connection_timeout=30)
    session = cluster.connect(args.keyspace)
    session.default_timeout = 60
    return cluster, session


def find_bodies(args):
    """[(scene key, name, uuid)] of the planets and moons of the database."""
    cluster, session = connect(args)
    bodies = []
    for row in session.execute("SELECT uuid, data, scenename FROM items WHERE object_def = 'planet'"):
        key = (row.scenename or "").rsplit("/", 1)[-1].removesuffix(".tscn")
        name = json.loads(row.data)[0].get("name", "?")
        if key not in RADIUS_KM:
            sys.exit(f"no radius known for body {name} ({row.scenename})")
        bodies.append((key, name, row.uuid))
    cluster.shutdown()
    keys = [key for key, _, _ in bodies]
    if len(set(keys)) != len(keys):
        sys.exit(f"several planets share a scene, clean the database first: {sorted(keys)}")
    return sorted(bodies)


_session = None
_insert = None


def prepare_insert(session):
    return session.prepare(
        "INSERT INTO items (uuid, object_def, data, parent_id, scenename, position, rotation, place) "
        "VALUES (?, ?, ?, ?, ?, ?, ?, ?)"
    )


def init_worker(args):
    global _session, _insert
    _, _session = connect(args)
    _insert = prepare_insert(_session)


def write_chunk(job):
    """Writes one chunk, trying again what failed. Returns (key, written, retries, error)."""
    from cassandra.concurrent import execute_concurrent_with_args

    key, parent_id, radius_m, first, last, concurrency = job
    rows = boxes(key, parent_id, radius_m, first, last)
    total, retries, error = len(rows), 0, None
    for attempt in range(MAX_ATTEMPTS):
        results = execute_concurrent_with_args(
            _session, _insert, rows, concurrency=concurrency, raise_on_first_error=False)
        failed = [row for row, (ok, _) in zip(rows, results) if not ok]
        if not failed:
            return key, total, retries, None
        error = next(str(result) for ok, result in results if not ok)
        rows = failed
        retries += len(failed)
        time.sleep(min(30.0, 0.5 * 2 ** attempt))
    return key, total - len(rows), retries, error


def fill(args, bodies):
    targets = [(key, parent_id, RADIUS_KM[key] * 1000.0, args.per_body) for key, _, parent_id in bodies]
    targets.append((SPACE, "", 0.0, args.space))
    jobs = [
        (key, parent_id, radius_m, first, min(first + CHUNK, count), args.concurrency)
        for key, parent_id, radius_m, count in targets
        for first in range(0, count, CHUNK)
    ]
    total = sum(count for _, _, _, count in targets)
    print(f"{total} boxes to write on {len(bodies)} bodies and in space, {args.workers} writers")

    written, retries, errors = Counter(), 0, []
    start = last_report = time.monotonic()
    with multiprocessing.Pool(args.workers, init_worker, (args,)) as pool:
        for key, count, again, error in pool.imap_unordered(write_chunk, jobs):
            written[key] += count
            retries += again
            if error:
                errors.append(f"{key}: {error}")
                print(f"  ERROR {key}: {error}", file=sys.stderr)
            free_gb = shutil.disk_usage("/").free / 1e9
            if free_gb < args.min_free_gb:
                pool.terminate()
                sys.exit(f"stopped: only {free_gb:.0f} GB free on the disk of the node")
            now = time.monotonic()
            if now - last_report >= 10:
                last_report = now
                done = sum(written.values())
                rate = done / (now - start)
                print(f"{done}/{total} ({100 * done / total:.1f} %) {rate:.0f}/s "
                      f"left {(total - done) / rate / 60:.0f} min, {retries} retries, {free_gb:.0f} GB free")

    print(f"done in {time.monotonic() - start:.0f} s, {retries} retries, {len(errors)} chunk(s) in error")
    for key, _, _, count in targets:
        print(f"  {key:<11} {written[key]}/{count}{'' if written[key] == count else '  INCOMPLETE'}")
    return not errors and sum(written.values()) == total


def patch(args):
    """Writes the boxes around a village, or deletes them."""
    from cassandra.concurrent import execute_concurrent_with_args

    cluster, session = connect(args)
    villages = [
        (row.uuid, json.loads(row.data)[0].get("name") or "?", row.parent_id, json.loads(row.position))
        for row in session.execute(
            "SELECT uuid, data, parent_id, position FROM items WHERE object_def = 'poi_village'")
    ]
    found = [v for v in villages if args.patch in (v[0], v[1])]
    if len(found) != 1:
        names = ", ".join(sorted(f"{name} ({village})" for village, name, _, _ in found or villages))
        sys.exit(f"{len(found)} village(s) named {args.patch}, among: {names}")
    village, name, parent_id, position = found[0]
    centre = (position["x"], position["y"], position["z"])
    rows = patch_boxes(village, parent_id, centre, args.patch_radius, args.patch_boxes)
    if args.dry_run:
        print(*rows[:3], sep="\n")
        return True
    if args.unpatch:
        statement, rows = session.prepare("DELETE FROM items WHERE uuid = ?"), [row[:1] for row in rows]
    else:
        statement = prepare_insert(session)
    results = execute_concurrent_with_args(session, statement, rows, concurrency=args.concurrency,
                                           raise_on_first_error=False)
    errors = [str(result) for ok, result in results if not ok]
    cluster.shutdown()
    print(f"{len(rows) - len(errors)}/{len(rows)} boxes {'deleted' if args.unpatch else 'written'} within "
          f"{args.patch_radius:.0f} m of {name} ({village}) on {parent_id}, around {centre}")
    if errors:
        print(f"  {len(errors)} error(s), the first: {errors[0]}", file=sys.stderr)
    return not errors


def count_range(bounds):
    """Boxes per parent between two tokens, and how many of them are not where they should be."""
    low, high, radii = bounds
    counts, misplaced, others = Counter(), 0, 0
    rows = _session.execute(
        "SELECT parent_id, scenename, position FROM items WHERE token(uuid) > %s AND token(uuid) <= %s",
        (low, high))
    for row in rows:
        if row.scenename != SCENE:
            others += 1
            continue
        counts[row.parent_id or ""] += 1
        if row.parent_id:
            p = json.loads(row.position)
            distance = math.sqrt(p["x"] ** 2 + p["y"] ** 2 + p["z"] ** 2)
            if abs(distance - radii.get(row.parent_id, -1.0)) > 1.0:
                misplaced += 1
    return counts, misplaced, others


def verify(args, bodies):
    """Counts the boxes of the whole table, by token ranges: a global count(*) times out."""
    radii = {parent_id: RADIUS_KM[key] * 1000.0 for key, _, parent_id in bodies}
    parts, low, high = 1024, -(2 ** 63), 2 ** 63 - 1
    bounds = [low + (high - low) * i // parts for i in range(parts + 1)]
    ranges = [(bounds[i], bounds[i + 1], radii) for i in range(parts)]
    counts, misplaced, others = Counter(), 0, 0
    with multiprocessing.Pool(args.workers, init_worker, (args,)) as pool:
        for index, (found, wrong, rest) in enumerate(pool.imap_unordered(count_range, ranges), 1):
            counts.update(found)
            misplaced += wrong
            others += rest
            if index % 128 == 0:
                print(f"  {index}/{parts} ranges read, {sum(counts.values())} boxes")
    expected = {parent_id: args.per_body for _, _, parent_id in bodies}
    expected[""] = args.space
    names = {parent_id: f"{key} ({name})" for key, name, parent_id in bodies}
    names[""] = SPACE
    for parent_id in {**expected, **counts}:
        wanted = expected.get(parent_id, 0)
        found = counts[parent_id]
        print(f"  {names.get(parent_id, 'UNKNOWN PARENT ' + parent_id):<24} {found}/{wanted}"
              f"{'' if found == wanted else '  DIFFERENT'}")
    print(f"{sum(counts.values())} hauling boxes, {misplaced} off their sphere, {others} other objects")
    return misplaced == 0 and all(counts[p] == n for p, n in expected.items()) and set(counts) <= set(expected)


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--per-body", type=int, default=1000, help="boxes on each planet and moon")
    parser.add_argument("--space", type=int, default=10, help="boxes in space")
    parser.add_argument("--bodies", help="only these bodies, comma separated (tarsis_3,tarsis_3_1)")
    parser.add_argument("--host", default="service-persistence-scylladb")
    parser.add_argument("--keyspace", default="dyingstar")
    parser.add_argument("--workers", type=int, default=4, help="writer processes")
    parser.add_argument("--concurrency", type=int, default=64, help="writes in flight per writer")
    parser.add_argument("--min-free-gb", type=float, default=40.0, help="stop under this much free disk")
    parser.add_argument("--patch", help="fill the surroundings of this village (name or uuid) instead")
    parser.add_argument("--patch-boxes", type=int, default=5000, help="boxes around the village")
    parser.add_argument("--patch-radius", type=float, default=5000.0, help="how far from it, in metres")
    parser.add_argument("--unpatch", action="store_true", help="delete the boxes of --patch")
    parser.add_argument("--dry-run", action="store_true", help="print a few boxes, write nothing")
    parser.add_argument("--verify", action="store_true", help="count the boxes, write nothing")
    args = parser.parse_args()
    if args.unpatch and not args.patch:
        parser.error("--unpatch needs --patch")
    if args.patch:
        sys.exit(0 if patch(args) else 1)

    bodies = find_bodies(args)
    if args.bodies:
        wanted = set(args.bodies.split(","))
        unknown = wanted - {key for key, _, _ in bodies}
        if unknown:
            sys.exit(f"not in the database: {', '.join(sorted(unknown))}")
        bodies = [body for body in bodies if body[0] in wanted]
    if not bodies:
        sys.exit("no planet in the database: start Horizon once so that it creates them")
    for key, name, parent_id in bodies:
        print(f"{key:<11} {name:<9} {parent_id} radius {RADIUS_KM[key]} km")

    if args.dry_run:
        for key, _, parent_id in bodies:
            print(boxes(key, parent_id, RADIUS_KM[key] * 1000.0, 0, 1)[0])
        print(boxes(SPACE, "", 0.0, 0, 1)[0])
        return
    ok = verify(args, bodies) if args.verify else fill(args, bodies)
    sys.exit(0 if ok else 1)


if __name__ == "__main__":
    main()
