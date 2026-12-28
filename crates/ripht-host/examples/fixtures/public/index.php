<?php

declare(strict_types=1);

/**
 * Front controller and router.
 *
 * Auto-routing, the way segment-based auto-routing does it: the URL picks a controller file,
 * the next segment names a method on the class that file declares, and
 * whatever follows becomes that method's arguments. Finding the file, loading
 * the class and calling the method is this file's job -- the controllers are
 * plain classes that contain no dispatch code and know nothing about HTTP.
 *
 *   /                          Home::index()
 *   /about                     Home::about()          no About controller, so the default one answers
 *   /api/v1/users                Api\V1\Users::index()
 *   /api/v1/users/getUsers       Api\V1\Users::getUsers()
 *   /api/v1/users/getUser/2      Api\V1\Users::getUser('2')
 *   /api/v1/users.php/getUsers   the same -- the extension is optional
 *
 * Controllers live in `app/`, outside the public root, so none of them is
 * reachable as a file.
 */

const CONTROLLERS = __DIR__ . '/../app/Controllers';
const CONTROLLER_NAMESPACE = 'App\\Controllers';
const DEFAULT_CONTROLLER = ['Home'];
const DEFAULT_ACTION = 'index';

/**
 * The request path, as segments.
 *
 * @return list<string>
 */
function segments(): array
{
    $path = parse_url($_SERVER['REQUEST_URI'] ?? '/', PHP_URL_PATH);

    return array_values(array_filter(
        explode('/', is_string($path) ? $path : ''),
        static fn (string $segment): bool => $segment !== '',
    ));
}

/**
 * Maps URL segments onto a controller class, refusing any segment that is not
 * a plain name -- which is what stops a request walking out of the controller
 * directory. A trailing `.php` on the last segment is accepted and ignored.
 *
 * @param list<string> $segments
 *
 * @return class-string|null
 */
function controller(array $segments): ?string
{
    $parts = [];

    foreach ($segments as $index => $segment) {
        if ($index === count($segments) - 1) {
            $segment = (string) preg_replace('/\.php$/i', '', $segment);
        }

        if (preg_match('/^[A-Za-z][A-Za-z0-9_]*$/', $segment) !== 1) {
            return null;
        }

        $parts[] = ucfirst($segment);
    }

    if ($parts === []) {
        return null;
    }

    $file = CONTROLLERS . '/' . implode('/', $parts) . '.php';

    if (! is_file($file)) {
        return null;
    }

    require_once $file;

    $class = CONTROLLER_NAMESPACE . '\\' . implode('\\', $parts);

    return class_exists($class) ? $class : null;
}

/**
 * Longest matching prefix wins, so a controller may sit in a subdirectory and
 * still leave room for a method and its arguments behind it.
 *
 * @param list<string> $segments
 *
 * @return array{class-string, string, list<string>}|null
 */
function route(array $segments): ?array
{
    for ($length = count($segments); $length >= 0; $length--) {
        $class = controller($length === 0 ? DEFAULT_CONTROLLER : array_slice($segments, 0, $length));

        if ($class === null) {
            continue;
        }

        return [$class, $segments[$length] ?? DEFAULT_ACTION, array_slice($segments, $length + 1)];
    }

    return null;
}

/**
 * The public instance methods a controller declares itself. Inherited, static
 * and magic methods are not routable, so a URL cannot reach something that was
 * never written to answer one.
 *
 * @param class-string $class
 *
 * @return list<string>
 */
function actions(string $class): array
{
    $actions = [];

    foreach ((new ReflectionClass($class))->getMethods(ReflectionMethod::IS_PUBLIC) as $method) {
        if ($method->isStatic() || $method->isConstructor()) {
            continue;
        }

        if ($method->getDeclaringClass()->getName() !== $class) {
            continue;
        }

        $actions[] = $method->getName();
    }

    return $actions;
}

/**
 * @param array<string, mixed> $body
 */
function send(array $body): void
{
    echo json_encode($body, JSON_PRETTY_PRINT | JSON_UNESCAPED_SLASHES), "\n";
}

/**
 * @param array<string, mixed> $detail
 */
function fail(int $status, string $message, array $detail = []): never
{
    http_response_code($status);
    send(['error' => $message] + $detail);

    exit;
}

header('Content-Type: application/json');

$segments = segments();
$route = route($segments);

if ($route === null) {
    fail(404, 'no controller matches this path', ['path' => '/' . implode('/', $segments)]);
}

[$class, $action, $arguments] = $route;

if (! in_array($action, actions($class), true)) {
    fail(404, 'that controller has no such action', [
        'controller' => $class,
        'requested' => $action,
        'actions' => actions($class),
    ]);
}

$required = (new ReflectionMethod($class, $action))->getNumberOfRequiredParameters();

if (count($arguments) < $required) {
    fail(400, 'that action needs more path segments than the URL supplied', [
        'controller' => $class,
        'action' => $action,
        'required' => $required,
        'supplied' => count($arguments),
    ]);
}

send((new $class())->{$action}(...$arguments));
